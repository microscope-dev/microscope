//! Tab-completion context and candidate generation for the CLI REPL.
//!
//! Caches module-level symbols separately from per-stop frame locals so completion
//! refreshes stay cheap across steps within the same set of loaded modules.

use std::sync::Arc;

use super::Cli;
use super::commands::{COMMANDS, Command, INFO_SUBCOMMANDS, resolve_command};
use crate::present::complete::Completing;

#[derive(Clone, Debug, Default)]
pub struct Context {
    pub aliases: Arc<[String]>,

    pub functions: Arc<[String]>,

    pub files: Arc<[String]>,

    pub breakpoints: Arc<[String]>,
    pub watchpoints: Arc<[String]>,
    pub displays: Arc<[String]>,

    pub names: Arc<[String]>,

    pub globals: Arc<[String]>,
}

#[derive(Clone, Debug)]
pub struct Code {
    modules: Vec<microscope_engine::ModuleId>,
    functions: Arc<[String]>,
    files: Arc<[String]>,
    globals: Arc<[String]>,
}

#[derive(Clone, Debug)]
pub struct Names {
    frame: (
        microscope_engine::StopId,
        Option<microscope_engine::StackFrameId>,
    ),
    names: Arc<[String]>,
}

impl Cli {
    pub async fn completion_context(&self) -> Context {
        let snapshot = self.debugger().snapshot().await.ok();
        let code = self.completion_code().await;
        let names = match snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.stop_id.map(|stop| (stop, snapshot.selected_frame)))
        {
            Some(frame) => self.frame_names(frame).await,
            None => Arc::default(),
        };

        let (breakpoints, watchpoints) =
            snapshot.as_ref().map_or_else(Default::default, |snapshot| {
                (
                    snapshot
                        .breakpoints
                        .iter()
                        .map(|breakpoint| breakpoint.id.to_string())
                        .collect(),
                    snapshot
                        .watchpoints
                        .iter()
                        .map(|watchpoint| format!("w{}", watchpoint.id))
                        .collect(),
                )
            });

        Context {
            aliases: self
                .session
                .settings
                .config
                .aliases
                .keys()
                .cloned()
                .collect(),
            functions: code.functions,
            files: code.files,
            breakpoints,
            watchpoints,
            displays: self
                .ui
                .displays
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .list
                .iter()
                .map(|display| display.id.to_string())
                .collect(),
            names,
            globals: code.globals,
        }
    }

    async fn completion_code(&self) -> Code {
        let modules = match self.debugger().loaded_modules().await {
            Ok(loaded) => loaded
                .modules
                .iter()
                .map(|record| record.module.id)
                .collect(),
            Err(_) => Vec::new(),
        };

        let cached = self
            .ui
            .completion_code
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(|code| code.modules == modules);
        if let Some(code) = cached {
            return code;
        }

        let code = self.code_names(modules).await;
        *self
            .ui
            .completion_code
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(code.clone());
        code
    }

    async fn frame_names(
        &self,
        frame: (
            microscope_engine::StopId,
            Option<microscope_engine::StackFrameId>,
        ),
    ) -> Arc<[String]> {
        let cached = self
            .ui
            .completion_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(|names| names.frame == frame);
        if let Some(names) = cached {
            return names.names;
        }

        let names: Arc<[String]> = self.debugger().variables().await.map_or_else(
            |_| Arc::default(),
            |variables| {
                variables
                    .variables
                    .iter()
                    .map(|variable| variable.name.to_string())
                    .collect()
            },
        );

        *self
            .ui
            .completion_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Names {
            frame,
            names: names.clone(),
        });

        names
    }

    async fn code_names(&self, modules: Vec<microscope_engine::ModuleId>) -> Code {
        let mut functions = std::collections::BTreeSet::new();
        let mut files = std::collections::BTreeSet::new();
        let mut globals = std::collections::BTreeSet::new();

        for image in self.session.loaded_images().await {
            for function in image.functions() {
                functions.insert(function.name().to_string());
            }

            for symbol in image.symbols() {
                if symbol.kind() == microscope_engine::SymbolKind::Function
                    && symbol.extent().is_some()
                {
                    functions.insert(symbol.name().to_string());
                }
            }

            for file in image.source_files() {
                if let Some(name) = file.path.file_name().and_then(|name| name.to_str()) {
                    files.insert(name.to_owned());
                }
            }

            for global in image.globals() {
                globals.insert(global.qualified_name.to_string());
            }
        }

        Code {
            modules,
            functions: functions.into_iter().collect(),
            files: files.into_iter().collect(),
            globals: globals.into_iter().collect(),
        }
    }

    pub async fn member_names(&self, base: &str) -> Vec<String> {
        let Ok(expression) = microscope_engine::Expression::parse(base) else {
            return Vec::new();
        };

        let Ok(microscope_engine::Evaluation::Value { value, .. }) =
            self.debugger().evaluate(&expression).await
        else {
            return Vec::new();
        };

        let mut state = value.state;

        if let microscope_engine::VariableState::Available {
            children: microscope_engine::ValueChildren::NotApplicable,
            dereference: microscope_engine::DereferenceState::Available(reference),
            ..
        } = &state
            && let Ok(pointee) = self.debugger().dereference(reference.clone()).await
        {
            state = pointee.state;
        }

        let microscope_engine::VariableState::Available {
            children: microscope_engine::ValueChildren::Available(children),
            ..
        } = state
        else {
            return Vec::new();
        };

        let Ok(page) = self
            .debugger()
            .value_children(
                children,
                microscope_engine::ValueChildQuery {
                    offset: 0,
                    limit: 256,
                },
            )
            .await
        else {
            return Vec::new();
        };

        page.children
            .iter()
            .filter_map(|child| match &child.relationship {
                microscope_engine::ValueChildRelationship::Member(member) if !member.artificial => {
                    member.name.as_deref().map(str::to_owned)
                }
                microscope_engine::ValueChildRelationship::Field { name } => Some(name.to_string()),
                _ => None,
            })
            .collect()
    }
}

const BREAK_OPTIONS: &[&str] = &["if", "hits", "log", "disabled"];
const SIGNAL_ACTIONS: &[&str] = &["stop", "nostop", "print", "noprint", "pass", "nopass"];

fn exception_words(argument: usize, first: Option<&str>) -> Vec<String> {
    if argument == 0 {
        let mut words: Vec<String> = microscope_engine::ExceptionStops::filters()
            .iter()
            .map(|filter| filter.id.to_owned())
            .collect();
        words.push("syscall".to_owned());
        words
    } else if first == Some("syscall") {
        let mut words = words_of(&["entry", "exit", "if"]);
        words.extend(
            microscope_engine::syscalls::table::calls(microscope_engine::syscalls::Abi::X86_64)
                .iter()
                .map(|&(_, name)| name.to_owned()),
        );
        words
    } else {
        words_of(&["on", "off"])
    }
}

const TOGGLES: [&str; 2] = ["views", "runtime-frames"];
const DRAW_RENDERERS: [&str; 10] = [
    "bar-chart",
    "bitmap",
    "bits",
    "box-plot",
    "donut-chart",
    "flame-graph",
    "heatmap",
    "histogram",
    "line-plot",
    "scatter-plot",
];
const DRAW_OPTIONS: [&str; 5] = ["-i", "--interactive", "-r", "--renderer", "--set"];

fn split_completion_prefix(line: &str, position: usize) -> (&str, usize) {
    let mut pos = position.min(line.len());
    while pos > 0 && !line.is_char_boundary(pos) {
        pos -= 1;
    }
    let before = &line[..pos];
    let start = before
        .char_indices()
        .rfind(|&(_, ch)| ch.is_whitespace())
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    (before, start)
}

#[expect(
    clippy::too_many_lines,
    reason = "single command-completion dispatch table"
)]
pub fn complete(
    line: &str,
    position: usize,
    context: &Context,
    fields: &mut dyn FnMut(&str) -> Vec<String>,
) -> (usize, Vec<String>) {
    let (before, start) = split_completion_prefix(line, position);
    let word = &before[start..];
    let words = before[..start].split_whitespace().collect::<Vec<_>>();
    let Some(first) = words.first() else {
        let names = COMMANDS
            .iter()
            .map(|spec| spec.name.to_owned())
            .chain(context.aliases.iter().cloned());
        return (start, matching(word, names));
    };

    let Ok(spec) = resolve_command(first.split_once('/').map_or(first, |(name, _)| name)) else {
        return (start, Vec::new());
    };

    let argument = words.len() - 1;
    let ids = |all: bool, watches: bool| {
        let ids = if watches {
            &context.watchpoints
        } else {
            &context.breakpoints
        };

        ids.iter()
            .cloned()
            .chain((all && argument == 0).then(|| "all".to_owned()))
            .collect::<Vec<_>>()
    };

    let candidates = match spec.command {
        command if argument == 0 && takes_location(command) => {
            return location(word, start, context);
        }
        Command::Break | Command::Tbreak => {
            return expression(before, context, fields, BREAK_OPTIONS);
        }
        Command::Address => context.functions.to_vec(),
        Command::Delete | Command::Enable | Command::Disable => {
            let mut ids = ids(true, false);
            ids.extend(context.watchpoints.iter().cloned());
            ids
        }
        Command::Ignore | Command::Hits | Command::Condition if argument == 0 => {
            let mut ids = ids(false, false);
            ids.extend(context.watchpoints.iter().cloned());
            ids
        }
        Command::Unwatch => ids(true, true),
        Command::Undisplay => context
            .displays
            .iter()
            .cloned()
            .chain((argument == 0).then(|| "all".to_owned()))
            .collect(),
        Command::Info if argument == 0 => words_of(&INFO_SUBCOMMANDS),
        Command::Info if words.get(1) == Some(&"symbol") => context.functions.to_vec(),
        Command::Info if words.get(1) == Some(&"view") => {
            return expression(before, context, fields, &[]);
        }
        Command::Save if argument == 0 => words_of(&["breakpoints"]),
        Command::Views if argument == 0 => {
            words_of(&["load", "clear", "check", "explain", "record"])
        }
        Command::Handle if argument == 0 => microscope_engine::signal_codes()
            .filter_map(microscope_engine::signal_name)
            .collect(),
        Command::Handle => words_of(SIGNAL_ACTIONS),
        Command::Catch => exception_words(argument, words.get(1).copied()),
        Command::Help if argument == 0 => {
            COMMANDS.iter().map(|spec| spec.name.to_owned()).collect()
        }
        Command::Set if argument == 0 && !word.contains(['=', '.']) => {
            let mut candidates = words_of(&["var", "views", "step-runtime", "runtime-frames"]);
            candidates.extend(context.names.iter().cloned());
            candidates
        }
        Command::Set if words.get(1) == Some(&"step-runtime") => {
            words_of(&["on", "library", "off"])
        }
        Command::Set if TOGGLES.contains(words.get(1).unwrap_or(&"")) => words_of(&["on", "off"]),
        Command::Condition | Command::Ignore | Command::Hits => {
            return expression(before, context, fields, &[]);
        }

        Command::Draw if matches!(words.last().copied(), Some("-r" | "--renderer")) => {
            words_of(&DRAW_RENDERERS)
        }
        Command::Draw => return expression(before, context, fields, &DRAW_OPTIONS),

        Command::Print
        | Command::Pp
        | Command::Call
        | Command::Display
        | Command::Whatis
        | Command::Ptype
        | Command::Set
        | Command::Watch
        | Command::AccessWatch
        | Command::ReadWatch => {
            let options: &[&str] = match spec.command {
                Command::Watch | Command::AccessWatch | Command::ReadWatch if argument != 0 => {
                    &["if"]
                }
                _ => &[],
            };

            return expression(before, context, fields, options);
        }
        _ => Vec::new(),
    };

    (start, matching(word, candidates))
}

const fn takes_location(command: Command) -> bool {
    matches!(
        command,
        Command::Break | Command::Tbreak | Command::Advance | Command::Jump | Command::Disassemble
    )
}

fn words_of(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn matching(word: &str, candidates: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut matching = candidates
        .into_iter()
        .filter(|candidate| candidate.starts_with(word))
        .collect::<Vec<_>>();
    matching.sort();
    matching.dedup();
    matching
}

fn location(word: &str, start: usize, context: &Context) -> (usize, Vec<String>) {
    if let Some((file, function)) = word.split_once(':') {
        let start = start + file.len() + 1;
        return (start, matching(function, context.functions.iter().cloned()));
    }

    let candidates = context
        .functions
        .iter()
        .cloned()
        .chain(context.files.iter().map(|file| format!("{file}:")));

    (start, matching(word, candidates))
}

fn expression(
    line: &str,
    context: &Context,
    fields: &mut dyn FnMut(&str) -> Vec<String>,
    keywords: &[&str],
) -> (usize, Vec<String>) {
    let (completing, partial, start) = crate::present::complete::completing(line);

    let candidates = match completing {
        Completing::Member { base } => fields(base),
        Completing::Name { .. } => context
            .names
            .iter()
            .chain(context.globals.iter())
            .cloned()
            .chain(keywords.iter().map(|keyword| (*keyword).to_owned()))
            .collect(),
        _ => Vec::new(),
    };

    (start, matching(partial, candidates))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Context, complete};

    fn names(words: &[&str]) -> Arc<[String]> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn candidates_come_from_the_context_the_line_is_in() {
        let context = Context {
            aliases: names(&["bb"]),
            functions: names(&["caller", "counted", "main"]),
            files: names(&["hit-counts.c", "main.c"]),
            breakpoints: names(&["1", "2"]),
            watchpoints: names(&["w1"]),
            displays: names(&["1"]),
            names: names(&["call", "record", "records"]),
            globals: names(&["global_record"]),
        };

        let mut asked = Vec::new();
        let mut fields = |base: &str| {
            asked.push(base.to_owned());
            vec!["inner".to_owned(), "values".to_owned()]
        };

        let mut at_end = |line: &str| complete(line, line.len(), &context, &mut fields);

        assert_eq!(
            at_end("dis"),
            (0, names(&["disable", "disassemble", "display"]).to_vec())
        );
        assert_eq!(
            at_end("b"),
            (
                0,
                names(&["backtrace", "bb", "break", "breakpoints"]).to_vec()
            )
        );
        assert_eq!(
            at_end("break c"),
            (6, names(&["caller", "counted"]).to_vec())
        );
        assert_eq!(
            at_end("tbreak ma"),
            (7, names(&["main", "main.c:"]).to_vec())
        );
        assert_eq!(
            at_end("break hit-counts.c:co"),
            (19, names(&["counted"]).to_vec())
        );
        assert_eq!(at_end("break main if ca"), (14, names(&["call"]).to_vec()));
        assert_eq!(at_end("break main h"), (11, names(&["hits"]).to_vec()));
        assert_eq!(
            at_end("delete "),
            (7, names(&["1", "2", "all", "w1"]).to_vec())
        );
        assert_eq!(at_end("unwatch "), (8, names(&["all", "w1"]).to_vec()));
        assert_eq!(at_end("info b"), (5, names(&["breakpoints"]).to_vec()));
        assert_eq!(at_end("p rec"), (2, names(&["record", "records"]).to_vec()));
        assert_eq!(
            at_end("p/x 1 + rec"),
            (8, names(&["record", "records"]).to_vec())
        );
        assert_eq!(at_end("p record.in"), (9, names(&["inner"]).to_vec()));
        assert_eq!(
            at_end("pp records[1 + call]->"),
            (22, names(&["inner", "values"]).to_vec())
        );
        assert_eq!(
            at_end("p 0..rec"),
            (5, names(&["record", "records"]).to_vec())
        );
        assert_eq!(
            at_end("handle SIGUSR1 no"),
            (15, names(&["nopass", "noprint", "nostop"]).to_vec())
        );
        assert_eq!(asked, ["record", "records[1 + call]"]);
    }

    #[test]
    fn complete_handles_multibyte_unicode_whitespace_and_non_boundary_positions() {
        let names = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let context = Context {
            functions: names(&["main"]).into(),
            ..Context::default()
        };
        let mut fields = |_: &str| Vec::new();

        // Non-breaking space (U+00A0, 2 UTF-8 bytes) after "break"
        let nbsp_line = "break\u{00A0}ma";
        let (start, candidates) = complete(nbsp_line, nbsp_line.len(), &context, &mut fields);
        assert_eq!(start, "break\u{00A0}".len());
        assert_eq!(candidates, vec!["main".to_owned()]);

        // Ideographic space (U+3000, 3 UTF-8 bytes) after "break"
        let ideo_line = "break\u{3000}ma";
        let (start, candidates) = complete(ideo_line, ideo_line.len(), &context, &mut fields);
        assert_eq!(start, "break\u{3000}".len());
        assert_eq!(candidates, vec!["main".to_owned()]);

        // Mid-UTF-8-character position and out-of-bounds position must clamp safely without panicking.
        let mid_pos = "break".len() + 1; // inside U+3000
        let (clamped_start, _) = complete(ideo_line, mid_pos, &context, &mut fields);
        assert_eq!(clamped_start, 0);
        let (oob_start, oob_candidates) =
            complete(ideo_line, ideo_line.len() + 50, &context, &mut fields);
        assert_eq!(oob_start, "break\u{3000}".len());
        assert_eq!(oob_candidates, vec!["main".to_owned()]);
    }
}
