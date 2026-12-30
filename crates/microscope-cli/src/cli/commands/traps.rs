use std::fmt::Write as _;

use anyhow::{Context as _, Result, anyhow, bail};
use microscope_engine::{BreakpointSpec, HitComparison, HitCondition, LineNumber, WatchAccess};

use super::super::CommandSession;
use super::super::format::{self, plural};
use super::super::terminal::{Renderer, Role};
use super::parse::{
    CountedId, FrameLine, describe_ids, expression_error, frame_line, is_python_function_name,
    known_ids, parse_break, parse_count, parse_counted_id, parse_expression, parse_watch_location,
    python_name_hint,
};
use super::{
    CommandSpec, MAX_RBREAK, apply_signal_action, executes_programs, is_python,
    parse_breakpoint_location,
};

pub(super) async fn delete(
    session: &CommandSession,
    words: &[&str],
    watches: bool,
    spec: &CommandSpec,
) -> Result<String> {
    let renderer = session.renderers.stdout();
    let (caught, words) = delete_catchpoints(session, words, spec).await?;
    if words.is_empty() && !caught.is_empty() {
        return Ok(format::deleted(&caught.join(", "), renderer));
    }

    let words = words.as_slice();
    let Some(ids) = existing_ids(session, words, watches, spec).await? else {
        let what = if watches {
            plural(
                session.debugger().remove_all_watchpoints().await?.len() as u64,
                "watchpoint",
            )
        } else {
            plural(
                session
                    .group_debugger()
                    .remove_all_breakpoints()
                    .await?
                    .len() as u64,
                "breakpoint",
            )
        };

        return Ok(format::deleted(&what, renderer));
    };

    for &id in &ids {
        mutate_counted(session, id, CountedOp::Remove).await?;
    }

    Ok(format::deleted(&describe_ids(&ids, renderer), renderer))
}

enum CountedOp {
    Remove,
    SetEnabled(bool),
    SetHitCondition(Option<HitCondition>),
}

async fn all_counted_ids(session: &CommandSession) -> Result<Vec<CountedId>> {
    let snapshot = session.debugger().snapshot().await?;
    let breakpoints = session.group_debugger().snapshot().await?.breakpoints;
    Ok(breakpoints
        .iter()
        .map(|breakpoint| CountedId::Breakpoint(breakpoint.id))
        .chain(
            snapshot
                .watchpoints
                .iter()
                .map(|watchpoint| CountedId::Watchpoint(watchpoint.id)),
        )
        .collect())
}

async fn mutate_counted(session: &CommandSession, id: CountedId, op: CountedOp) -> Result<()> {
    match (id, op) {
        (CountedId::Breakpoint(id), CountedOp::Remove) => {
            session.group_debugger().remove_breakpoint(id).await?;
        }
        (CountedId::Watchpoint(id), CountedOp::Remove) => {
            session.debugger().remove_watchpoint(id).await?;
        }
        (CountedId::Breakpoint(id), CountedOp::SetEnabled(enabled)) => {
            session
                .group_debugger()
                .set_breakpoint_enabled(id, enabled)
                .await?;
        }
        (CountedId::Watchpoint(id), CountedOp::SetEnabled(enabled)) => {
            session
                .debugger()
                .set_watchpoint_enabled(id, enabled)
                .await?;
        }
        (CountedId::Breakpoint(id), CountedOp::SetHitCondition(condition)) => {
            session
                .group_debugger()
                .set_breakpoint_hit_condition(id, condition)
                .await?;
        }
        (CountedId::Watchpoint(id), CountedOp::SetHitCondition(condition)) => {
            session
                .debugger()
                .set_watchpoint_hit_condition(id, condition)
                .await?;
        }
    }
    Ok(())
}

async fn counted_hit_count(session: &CommandSession, id: CountedId) -> Result<u64> {
    let snapshot = session.debugger().snapshot().await?;
    match id {
        CountedId::Breakpoint(id) => snapshot
            .breakpoints
            .iter()
            .find(|breakpoint| breakpoint.id == id)
            .map(|breakpoint| breakpoint.hit_count),
        CountedId::Watchpoint(id) => snapshot
            .watchpoints
            .iter()
            .find(|watchpoint| watchpoint.id == id)
            .map(|watchpoint| watchpoint.hit_count),
    }
    .ok_or_else(|| anyhow!("{} was not found", id.describe(Renderer::new(false))))
}

async fn existing_ids(
    session: &CommandSession,
    words: &[&str],
    watches: bool,
    spec: &CommandSpec,
) -> Result<Option<Vec<CountedId>>> {
    let known = all_counted_ids(session).await?.into_iter().collect();
    known_ids(words, watches, &known, spec)
}

async fn build_breakpoint_options(
    session: &CommandSession,
    location: &BreakpointSpec,
    parsed: &super::parse::BreakLine<'_>,
    temporary: bool,
) -> Result<microscope_engine::BreakpointOptions> {
    let interprets_python = matches!(location, BreakpointSpec::Function(_))
        && session
            .loaded_images()
            .await
            .iter()
            .any(|image| crate::present::debug_information::interprets_python(image));
    Ok(crate::present::breakpoints::build_options(
        crate::present::breakpoints::BreakpointOptionSpec {
            hit_condition: parsed.hits,
            condition: parsed.condition,
            log_message: parsed.log.as_deref(),
            enabled: !parsed.disabled,
            temporary,
            pending: crate::present::breakpoints::default_pending(location),
            runtime_syntax: crate::present::breakpoints::uses_runtime_syntax(
                location,
                interprets_python,
            ),
        },
    )?)
}

pub(super) async fn add_breakpoint(
    session: &CommandSession,
    line: &str,
    temporary: bool,
    spec: &CommandSpec,
    keeps_breakpoints: bool,
) -> Result<String> {
    let parsed = parse_break(line, spec)?;

    let location = match parsed.location.as_deref() {
        Some(written) => match frame_line(written)? {
            Some(line) => frame_source(session, line).await?,
            None => parse_breakpoint_location(written)?.ok_or_else(|| spec.usage_error())?,
        },
        None => frame_source(session, FrameLine::Offset(0)).await?,
    };
    let location = qualify_local_source_for_launcher(session, location).await;

    let options = build_breakpoint_options(session, &location, &parsed, temporary).await?;

    let address = matches!(location, BreakpointSpec::Address(_));

    let mut waits_for_exec = false;
    let breakpoint =
        match session
            .group_debugger()
            .add_breakpoint_with(location.clone(), options.clone())
            .await
        {
            Ok(breakpoint) => breakpoint,
            Err(microscope_engine::Error::FunctionNotFound(ref missing))
                if matches!(location, BreakpointSpec::Function(_))
                    && is_python_function_name(missing)
                    && session.loaded_images().await.iter().any(|image| {
                        crate::present::debug_information::interprets_python(image)
                    }) =>
            {
                let python_location = BreakpointSpec::Function(format!("py:{missing}"));
                let options = microscope_engine::BreakpointOptions {
                    pending: true,
                    ..options
                };
                session
                    .group_debugger()
                    .add_breakpoint_with(python_location, options)
                    .await?
            }
            Err(error) => {
                if !may_wait_for_exec(session, &error).await {
                    return Err(suggest(session, error).await);
                }

                waits_for_exec = true;
                let options = microscope_engine::BreakpointOptions {
                    pending: true,
                    ..options
                };
                session
                    .group_debugger()
                    .add_breakpoint_with(location, options)
                    .await?
            }
        };

    let placed = placed(session, &breakpoint).await;
    let renderer = session.renderers.stdout();
    let mut output = format::breakpoint(&breakpoint, &placed, renderer);

    if waits_for_exec && breakpoint.locations.is_empty() {
        let _ = write!(
            output,
            "\n{}",
            renderer.paint(
                Role::Muted,
                "(pending: nothing loaded has it, and the program may execute one that does)"
            )
        );
        if let BreakpointSpec::Function(name) = &breakpoint.spec
            && let Some(guidance) = pending_function_guidance(session, name).await
        {
            let _ = write!(output, "\n{guidance}");
        }
        if session
            .loaded_images()
            .await
            .iter()
            .any(|image| is_go_toolchain(image))
        {
            let _ = write!(
                output,
                "\n{}",
                renderer.paint(
                    Role::Muted,
                    "(note: `go run` and `go test` build without DWARF debug info and run a child process; build first with `go build -gcflags='all=-N -l'` for full debugging)"
                )
            );
        }
    }

    if address && !temporary && keeps_breakpoints {
        let _ = write!(
            output,
            "\n{}",
            renderer.paint(
                Role::Muted,
                "(not kept for the next session: an address does not survive a rebuild)"
            )
        );
    }

    Ok(output)
}

pub(super) async fn rbreak(session: &CommandSession, pattern: &str) -> Result<String> {
    let regex = regex::Regex::new(pattern)
        .map_err(|error| anyhow!("invalid pattern '{pattern}': {error}"))?;
    let mut names = std::collections::BTreeSet::new();

    for image in session.loaded_images().await {
        for function in image.functions() {
            if image.instances_for_function(function.id()).next().is_some() {
                if regex.is_match(function.name()) {
                    names.insert(function.name().to_string());
                } else if let Some(demangled) = function.demangled_linkage_name()
                    && regex.is_match(&demangled)
                {
                    names.insert(demangled);
                }
            }
        }

        for symbol in image.symbols() {
            let shown = symbol
                .demangled_name()
                .unwrap_or_else(|| symbol.name().to_string());
            if symbol.kind() == microscope_engine::SymbolKind::Function
                && symbol.extent().is_some()
                && image.locate(symbol.address()).function.is_none()
                && regex.is_match(&shown)
            {
                names.insert(symbol.name().to_string());
            }
        }
    }

    match names.len() {
        0 => bail!("no function matches '{pattern}'"),
        count if count > MAX_RBREAK => bail!(
            "'{pattern}' matches {count} functions; rbreak sets at most {MAX_RBREAK}, so narrow the pattern"
        ),
        _ => {}
    }

    let mut lines = Vec::new();

    for name in names {
        let breakpoint = session
            .group_debugger()
            .add_breakpoint(BreakpointSpec::Function(name))
            .await?;
        let placed = placed(session, &breakpoint).await;
        lines.push(format::breakpoint(
            &breakpoint,
            &placed,
            session.renderers.stdout(),
        ));
    }

    Ok(lines.join("\n"))
}

pub(super) async fn save_breakpoint_commands(
    session: &CommandSession,
    file: &str,
) -> Result<String> {
    let snapshot = session.debugger().snapshot().await?;
    let (text, refused) =
        super::super::saved::commands(&snapshot.breakpoints, &session.settings.root);
    std::fs::write(file, text).with_context(|| format!("cannot write {file}"))?;
    let renderer = session.renderers.stdout();

    let mut output = format!(
        "{} {} to {}",
        renderer.paint(Role::Success, "saved"),
        plural(
            (snapshot.breakpoints.len() - refused.len()) as u64,
            "breakpoint"
        ),
        renderer.paint(Role::Metadata, file)
    );
    for (id, reason) in refused {
        let _ = write!(
            output,
            "\n{} {}: {reason}",
            renderer.paint(Role::Warning, "not saved:"),
            CountedId::Breakpoint(id).describe(renderer)
        );
    }

    Ok(output)
}

fn is_go_toolchain(image: &microscope_engine::ModuleImage) -> bool {
    image
        .source_files()
        .iter()
        .any(|file| file.path.ends_with("cmd/go/main.go"))
}

fn matched_elsewhere(
    image: &microscope_engine::ModuleImage,
    source: &microscope_engine::SourceFile,
    local: &std::path::Path,
    canonical: &std::path::Path,
) -> bool {
    let matched = source.path.as_path();
    if matched.is_absolute() {
        if matched == local || matched == canonical {
            return false;
        }
        return std::fs::canonicalize(matched)
            .ok()
            .is_none_or(|resolved| resolved != canonical);
    }

    // Stripped/trimpath `go` records its own entrypoint as `cmd/go/main.go`.
    is_go_toolchain(image) && !local.ends_with(matched) && !canonical.ends_with(matched)
}

async fn qualify_local_source_for_launcher(
    session: &CommandSession,
    location: BreakpointSpec,
) -> BreakpointSpec {
    let (BreakpointSpec::Source { path, .. } | BreakpointSpec::FileFunction { path, .. }) =
        &location
    else {
        return location;
    };
    if !path.is_relative() {
        return location;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return location;
    };
    let local = cwd.join(path);
    if !local.is_file() {
        return location;
    }
    let canonical = std::fs::canonicalize(&local).unwrap_or_else(|_| local.clone());
    let images = session.loaded_images().await;
    if !executes_programs(&images) {
        return location;
    }
    let loaded_has_local = images.iter().any(|image| {
        image.source_file_matching(&canonical).is_ok() || image.source_file_matching(&local).is_ok()
    });
    if loaded_has_local {
        return location;
    }
    let launcher_collides = images.iter().any(|image| {
        image
            .source_file_matching(path)
            .is_ok_and(|source| matched_elsewhere(image, source, &local, &canonical))
    });
    if !launcher_collides {
        return location;
    }

    match location {
        BreakpointSpec::Source { line, .. } => BreakpointSpec::Source {
            path: canonical,
            line,
        },
        BreakpointSpec::FileFunction { function, .. } => BreakpointSpec::FileFunction {
            path: canonical,
            function,
        },
        other => other,
    }
}

async fn may_wait_for_exec(session: &CommandSession, error: &microscope_engine::Error) -> bool {
    if !matches!(
        error,
        microscope_engine::Error::FunctionNotFound(_)
            | microscope_engine::Error::SourceFileNotFound(_)
    ) {
        return false;
    }

    executes_programs(&session.loaded_images().await) && hint(session, error).await.is_none()
}

async fn suggest(session: &CommandSession, error: microscope_engine::Error) -> anyhow::Error {
    match hint(session, &error).await {
        Some(hint) => anyhow!("{error}; {hint}"),
        None => error.into(),
    }
}

async fn pending_function_guidance(session: &CommandSession, name: &str) -> Option<String> {
    let images = session.loaded_images().await;
    if images
        .iter()
        .any(|image| !image.types_named(name).is_empty())
    {
        return Some(format!(
            "`{name}` is a loaded debug type; `break` needs a function or source line. Use `views explain {name}` to inspect its view"
        ));
    }

    let (_, leaf) = name.rsplit_once("::")?;
    if leaf.is_empty() {
        return None;
    }
    let suffix = format!("::{leaf}");
    let mut candidates = std::collections::BTreeSet::new();
    for image in &images {
        let names = image
            .functions()
            .filter(|function| {
                function.name().starts_with(leaf)
                    && image.instances_for_function(function.id()).next().is_some()
            })
            .map(|function| function.name().to_owned())
            .chain(
                image
                    .symbols()
                    .filter(|symbol| {
                        symbol.kind() == microscope_engine::SymbolKind::Function
                            && symbol.extent().is_some()
                            && symbol.name().contains(leaf)
                    })
                    .filter_map(microscope_engine::Symbol::demangled_name),
            );
        for shown in names {
            if shown != name
                && (shown
                    .strip_prefix(leaf)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('<'))
                    || shown
                        .rsplit_once(suffix.as_str())
                        .is_some_and(|(_, rest)| rest.is_empty() || rest.starts_with('<')))
            {
                candidates.insert(shown);
                if candidates.len() > 3 {
                    candidates.pop_last();
                }
            }
        }
    }
    if candidates.is_empty() {
        return None;
    }
    Some(format!(
        "loaded names with the same final component (not selected):\n{}\nshowing at most 3 names; use an exact spelling with `break`, including any angle brackets, or choose a source line; the original breakpoint remains pending",
        candidates
            .into_iter()
            .map(|candidate| format!("  {candidate}"))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

async fn hint(session: &CommandSession, error: &microscope_engine::Error) -> Option<String> {
    match error {
        microscope_engine::Error::FunctionNotFound(name) => {
            let images = session.loaded_images().await;
            let names = images.iter().flat_map(|image| {
                image
                    .functions()
                    .map(microscope_engine::Function::name)
                    .chain(
                        image
                            .symbols()
                            .filter(|symbol| {
                                symbol.kind() == microscope_engine::SymbolKind::Function
                            })
                            .map(microscope_engine::Symbol::name),
                    )
            });
            let native = microscope_engine::suggest::did_you_mean(name, names);
            let python = python_name_hint(name, &session.debugger().module_image());

            match (native, python) {
                (Some(native), Some(python)) => {
                    let mut python = python.chars();
                    let first = python.next().map(|first| first.to_ascii_uppercase());

                    Some(format!(
                        "{native} {}{}",
                        first.unwrap_or_default(),
                        python.as_str()
                    ))
                }
                (native, python) => native.or(python),
            }
        }
        microscope_engine::Error::SourceFileNotFound(path) => {
            let images = session.loaded_images().await;
            let written = path.to_string_lossy();
            let names = images
                .iter()
                .flat_map(|image| image.source_files().iter())
                .filter_map(|file| file.path.file_name()?.to_str())
                .collect::<Vec<_>>();

            microscope_engine::suggest::did_you_mean(&written, names)
        }
        _ => None,
    }
}

pub(super) async fn frame_source(
    session: &CommandSession,
    line: FrameLine,
) -> Result<BreakpointSpec> {
    let location = session
        .debugger()
        .current_location()
        .await
        .map_err(|error| {
            anyhow!("no frame is selected to take a line from ({error}); give a location")
        })?;
    let (Some(source), Ok(image)) = (
        location.image.source.as_ref(),
        session
            .debugger()
            .loaded_module_image(location.module)
            .await,
    ) else {
        bail!("the selected frame has no source line");
    };

    let file = image
        .source_file(source.file)
        .ok_or_else(|| anyhow!("the selected frame has no source file"))?;

    let number = match line {
        FrameLine::Number(number) => number,
        FrameLine::Offset(offset) => source
            .line
            .get()
            .checked_add_signed(offset)
            .filter(|line| *line > 0)
            .ok_or_else(|| anyhow!("line {} {offset:+} is before the file", source.line))?,
    };

    Ok(BreakpointSpec::Source {
        path: file.path.as_ref().clone(),
        line: LineNumber::new(number)
            .ok_or_else(|| anyhow!("source line numbers are one-based"))?,
    })
}

pub(super) async fn placed(
    session: &CommandSession,
    breakpoint: &microscope_engine::Breakpoint,
) -> Vec<format::Placed> {
    placed_in(session, &session.group_debugger(), breakpoint).await
}

pub(super) async fn placed_in(
    session: &CommandSession,
    debugger: &microscope_engine::DebuggerHandle,
    breakpoint: &microscope_engine::Breakpoint,
) -> Vec<format::Placed> {
    let main = debugger.loaded_modules().await.ok().and_then(|loaded| {
        loaded
            .modules
            .iter()
            .find(|record| record.path.as_path() == debugger.module_image().path())
            .map(|record| record.module)
    });

    let mut placed = Vec::new();
    for resolved in breakpoint.ready_locations() {
        placed.push(
            place(
                session,
                debugger,
                resolved.location.clone(),
                resolved.code_instances.first().copied(),
                main,
            )
            .await,
        );
    }

    placed
}

async fn place(
    _session: &CommandSession,
    debugger: &microscope_engine::DebuggerHandle,
    location: microscope_engine::BreakpointLocation,
    selected: Option<microscope_engine::CodeInstanceId>,
    main: Option<microscope_engine::LoadedModule>,
) -> format::Placed {
    let mut placed = format::Placed {
        location: location.clone(),
        function: None,
        source: None,
        module: None,
    };

    let (image, address) = match location {
        microscope_engine::BreakpointLocation::Managed(managed) => {
            match managed.place {
                microscope_engine::ManagedPlace::Line { path, line } => {
                    placed.source = microscope_engine::LineNumber::new(u64::from(line))
                        .map(|line| (std::sync::Arc::new(std::path::PathBuf::from(&*path)), line));
                }
                microscope_engine::ManagedPlace::Function { name } => {
                    placed.function = Some(name);
                }
            }

            return placed;
        }
        microscope_engine::BreakpointLocation::Image(address) => {
            if let Some(runtime) = main.and_then(|main| main.virtual_address(address).ok()) {
                placed.location = microscope_engine::BreakpointLocation::Virtual(runtime);
            }

            (Some(debugger.module_image()), address)
        }
        microscope_engine::BreakpointLocation::Virtual(address) => {
            let Ok(description) = debugger.describe_address(address).await else {
                return placed;
            };

            let Some(module) = description.module else {
                return placed;
            };

            if module.path.as_path() != debugger.module_image().path() {
                placed.module = Some(std::sync::Arc::clone(&module.path));
            }

            (
                debugger.loaded_module_image(module.module).await.ok(),
                module.image.address,
            )
        }
    };

    let Some(image) = image else {
        return placed;
    };

    let located = image.locate(address);
    let chain = match &located.inline_frames {
        microscope_engine::InlineFrameLookup::Unique(chain) => &chain.instances[..],
        _ => &[],
    };
    let depth = selected.and_then(|selected| {
        if located.physical_instance == Some(selected) {
            Some(0)
        } else {
            Some(chain.iter().position(|instance| *instance == selected)? + 1)
        }
    });
    let call_site = depth
        .and_then(|depth| chain.get(depth))
        .and_then(|called| image.code_instance(*called))
        .and_then(|called| match called.kind() {
            microscope_engine::CodeInstanceKind::Inline { call_site } => call_site,
            microscope_engine::CodeInstanceKind::OutOfLine => None,
        });
    let (inline, source) = match call_site {
        Some(site) => (selected, Some(site)),
        None => (chain.last().copied(), located.source.clone()),
    };

    placed.function = inline
        .and_then(|instance| image.code_instance(instance))
        .and_then(|instance| image.function(instance.function()))
        .map(|function| std::sync::Arc::from(function.name()))
        .or_else(|| {
            located
                .function
                .as_ref()
                .map(|function| std::sync::Arc::clone(&function.name))
        })
        .or_else(|| {
            let symbol = image.symbolize(address)?;
            Some(format::code_name(None, Some(&symbol)).into())
        });

    placed.source = source.as_ref().and_then(|source| {
        image
            .source_file(source.file)
            .map(|file| (std::sync::Arc::clone(&file.path), source.line))
    });

    placed
}

pub(super) async fn set_enabled(
    session: &CommandSession,
    words: &[&str],
    enabled: bool,
    spec: &CommandSpec,
) -> Result<String> {
    let ids = if let Some(ids) = existing_ids(session, words, false, spec).await? {
        ids
    } else {
        all_counted_ids(session).await?
    };

    if ids.is_empty() {
        return Ok("no breakpoints or watchpoints".to_owned());
    }

    for &id in &ids {
        mutate_counted(session, id, CountedOp::SetEnabled(enabled)).await?;
    }

    let renderer = session.renderers.stdout();

    Ok(format!(
        "{} {}",
        renderer.paint(Role::Success, if enabled { "enabled" } else { "disabled" }),
        describe_ids(&ids, renderer)
    ))
}

pub(super) async fn hits(
    session: &CommandSession,
    id: &str,
    condition: &str,
    spec: &CommandSpec,
) -> Result<String> {
    let condition = match condition {
        "always" => None,
        condition => Some(condition.parse()?),
    };

    let renderer = session.renderers.stdout();

    Ok(match parse_counted_id(id, spec)? {
        CountedId::Breakpoint(id) => format::breakpoint_hit_condition(
            &session
                .group_debugger()
                .set_breakpoint_hit_condition(id, condition)
                .await?,
            renderer,
        ),
        CountedId::Watchpoint(id) => format::watchpoint_hit_condition(
            &session
                .debugger()
                .set_watchpoint_hit_condition(id, condition)
                .await?,
            renderer,
        ),
    })
}

pub(super) async fn condition(
    session: &CommandSession,
    id: &str,
    words: &[&str],
    spec: &CommandSpec,
) -> Result<String> {
    let id = parse_counted_id(id, spec)?;
    let renderer = session.renderers.stdout();

    let id = match id {
        CountedId::Breakpoint(id) => id,
        CountedId::Watchpoint(id) => {
            let condition = if words.is_empty() {
                None
            } else {
                Some(microscope_engine::Condition::parse(&words.join(" "))?)
            };
            return Ok(format::watchpoint_condition(
                &session
                    .debugger()
                    .set_watchpoint_condition(id, condition)
                    .await?,
                renderer,
            ));
        }
    };

    let py_syntax = session
        .group_debugger()
        .snapshot()
        .await?
        .breakpoints
        .iter()
        .find(|bp| bp.id == id)
        .is_some_and(|bp| is_python(&bp.spec));
    let condition = if words.is_empty() {
        None
    } else if py_syntax {
        Some(microscope_engine::Condition::parse_runtime(
            &words.join(" "),
        )?)
    } else {
        Some(microscope_engine::Condition::parse(&words.join(" "))?)
    };

    let breakpoint = session
        .group_debugger()
        .set_breakpoint_condition(id, condition)
        .await?;

    Ok(breakpoint.condition.as_ref().map_or_else(
        || {
            format!(
                "breakpoint {} stops unconditionally",
                renderer.paint(Role::Metadata, breakpoint.id)
            )
        },
        |condition| {
            format!(
                "breakpoint {} stops where {} holds",
                renderer.paint(Role::Metadata, breakpoint.id),
                renderer.paint(Role::Value, condition)
            )
        },
    ))
}

pub(super) async fn ignore(
    session: &CommandSession,
    id: &str,
    count: &str,
    spec: &CommandSpec,
) -> Result<String> {
    let id = parse_counted_id(id, spec)?;
    let count = parse_count(count).ok_or_else(|| spec.usage_error())?;
    let renderer = session.renderers.stdout();
    let condition = if count == 0 {
        None
    } else {
        let hits = counted_hit_count(session, id).await?;
        let first_stop = hits
            .checked_add(count)
            .and_then(|skipped| skipped.checked_add(1))
            .ok_or_else(|| anyhow!("ignore count {count} is too large"))?;

        Some(HitCondition::new(
            HitComparison::GreaterOrEqual,
            first_stop,
        )?)
    };

    mutate_counted(session, id, CountedOp::SetHitCondition(condition)).await?;

    Ok(if count == 0 {
        format!("{} stops at its next hit", id.describe(renderer))
    } else {
        format!(
            "{} ignores its next {}",
            id.describe(renderer),
            plural(count, "hit")
        )
    })
}

pub(super) async fn list_breakpoints(session: &CommandSession) -> Result<String> {
    let snapshot = session.group_debugger().snapshot().await?;
    let mut rows = Vec::new();

    for breakpoint in snapshot.breakpoints.iter() {
        rows.push((breakpoint, placed(session, breakpoint).await));
    }

    Ok(format::breakpoints(&rows, session.renderers.stdout()))
}

pub(super) async fn list_watchpoints(session: &CommandSession) -> Result<String> {
    Ok(format::watchpoints(
        &session.debugger().snapshot().await?.watchpoints,
        session.renderers.stdout(),
    ))
}

pub(super) async fn watch_stores(
    session: &CommandSession,
    arguments: &[&str],
    spec: &CommandSpec,
) -> Result<String> {
    match arguments {
        ["-w", rest @ ..] => watch(session, rest, WatchAccess::Write, spec).await,
        [target, ..] if !target.starts_with('-') => {
            watch(session, arguments, WatchAccess::Change, spec).await
        }
        _ => Err(spec.usage_error()),
    }
}

pub(super) async fn watch(
    session: &CommandSession,
    arguments: &[&str],
    access: WatchAccess,
    spec: &CommandSpec,
) -> Result<String> {
    let (argument, condition) = match arguments {
        [target] => (*target, None),
        [target, "if", condition @ ..] if !condition.is_empty() => (
            *target,
            Some(microscope_engine::Condition::parse(&condition.join(" "))?),
        ),
        _ => return Err(spec.usage_error()),
    };

    if !session
        .debugger()
        .watchpoint_capabilities()
        .access
        .contains(&access)
    {
        return Err(microscope_engine::Error::UnsupportedWatchAccess(access).into());
    }

    let options = microscope_engine::WatchpointOptions {
        condition,
        ..microscope_engine::WatchpointOptions::default()
    };

    let watchpoint = if let Some(location) = parse_watch_location(argument, spec)? {
        session
            .debugger()
            .add_watchpoint_with(location, access, options)
            .await?
    } else {
        let expression = parse_expression(argument)?;
        session
            .debugger()
            .watch_with(&expression, access, options)
            .await
            .map_err(|error| expression_error(argument, error))?
    };

    Ok(format::watchpoint_set(
        &watchpoint,
        session.renderers.stdout(),
    ))
}

pub(super) async fn list_signals(session: &CommandSession) -> Result<String> {
    let os = session.debugger().target_os();
    let mut policies = Vec::new();
    for code in microscope_engine::signal_codes_for(os) {
        policies.push((code, session.debugger().signal_policy(code).await?));
    }

    Ok(format::signal_policies(
        os,
        &policies,
        session.renderers.stdout(),
    ))
}

pub(super) async fn handle_signal(session: &CommandSession, arguments: &[&str]) -> Result<String> {
    let Some((&name, actions)) = arguments.split_first() else {
        bail!("handle needs a signal");
    };
    let os = session.debugger().target_os();
    let code = microscope_engine::signal_named_for(os, name)
        .ok_or_else(|| anyhow!("unknown signal '{name}'"))?;
    let mut policy = session.debugger().signal_policy(code).await?;

    for action in actions {
        apply_signal_action(&mut policy, action)?;
    }

    if arguments.len() > 1 {
        session.debugger().set_signal_policy(code, policy).await?;
    }

    Ok(format::signal_policies(
        os,
        &[(code, policy)],
        session.renderers.stdout(),
    ))
}
async fn catch_syscall(session: &CommandSession, rest: &str, spec: &CommandSpec) -> Result<String> {
    let rest = rest.trim_start().strip_prefix("syscall").unwrap_or(rest);
    let (words, condition) = match rest.split_once(" if ") {
        Some((words, condition)) => (words, Some(condition.trim())),
        None => rest
            .trim()
            .strip_prefix("if ")
            .map_or((rest, None), |condition| ("", Some(condition.trim()))),
    };

    let mut words = words.split_whitespace().peekable();
    let phase = match words.peek().copied() {
        Some("entry") => microscope_engine::CatchPhase::Entry,
        Some("exit") => microscope_engine::CatchPhase::Exit,
        _ => microscope_engine::CatchPhase::Both,
    };

    if phase != microscope_engine::CatchPhase::Both {
        words.next();
    }

    let mut calls = Vec::new();
    for word in words {
        let named = microscope_engine::syscalls::Abi::ALL
            .into_iter()
            .filter_map(|abi| {
                word.parse::<u32>().map_or_else(
                    |_| microscope_engine::syscalls::SyscallId::named(abi, word),
                    |number| {
                        (abi == microscope_engine::syscalls::Abi::X86_64)
                            .then(|| microscope_engine::syscalls::SyscallId::new(abi, number))
                    },
                )
            })
            .collect::<Vec<_>>();
        if named.is_empty() {
            bail!("no system call is named {word}");
        }

        calls.extend(named);
    }

    let condition = condition
        .filter(|condition| !condition.is_empty())
        .map(microscope_engine::Condition::parse)
        .transpose()
        .map_err(|error| anyhow!("{error}"))?;

    if rest.trim() == "if" {
        return Err(spec.usage_error());
    }

    let catchpoint = session
        .debugger()
        .add_catchpoint(calls.into(), phase, condition)
        .await?;
    Ok(format::catchpoint(&catchpoint, session.renderers.stdout()))
}

async fn delete_catchpoints<'a>(
    session: &CommandSession,
    words: &[&'a str],
    spec: &CommandSpec,
) -> Result<(Vec<String>, Vec<&'a str>)> {
    let renderer = session.renderers.stdout();
    let (catchpoints, others): (Vec<&str>, Vec<&str>) =
        words.iter().partition(|word| word.starts_with('c'));
    let mut deleted = Vec::new();

    for word in catchpoints {
        let id = word[1..]
            .parse()
            .map(microscope_engine::CatchpointId::new)
            .map_err(|_| spec.usage_error())?;
        session.debugger().remove_catchpoint(id).await?;
        deleted.push(format!(
            "catchpoint {}",
            renderer.paint(Role::Metadata, format!("c{id}"))
        ));
    }

    Ok((deleted, others))
}

pub fn exception_stops(session: &CommandSession) -> microscope_engine::ExceptionStops {
    session
        .exceptions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub async fn set_exception_stop(
    session: &CommandSession,
    id: &str,
    stops: bool,
) -> Result<microscope_engine::ExceptionStops> {
    set_exception_stop_with_filter(session, id, stops, None).await
}

async fn set_exception_stop_with_filter(
    session: &CommandSession,
    id: &str,
    stops: bool,
    raised_filter: Option<std::sync::Arc<str>>,
) -> Result<microscope_engine::ExceptionStops> {
    let mut chosen = exception_stops(session)
        .with(id, stops)
        .ok_or_else(|| anyhow!("no runtime reports exceptions as '{id}'"))?;
    if id == "python-raised" && stops {
        chosen = chosen.with_raised_filter(raised_filter);
    }
    session
        .debugger()
        .set_exception_stops(chosen.clone())
        .await?;

    *session
        .exceptions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = chosen.clone();

    Ok(chosen)
}

pub(super) async fn catch(
    session: &CommandSession,
    arguments: &[&str],
    rest: &str,
    spec: &CommandSpec,
) -> Result<String> {
    if arguments.first() == Some(&"syscall") {
        return catch_syscall(session, rest, spec).await;
    }

    if arguments.first() == Some(&"exec") {
        let stops = match arguments.get(1..) {
            Some([] | ["on"]) => true,
            Some(["off"]) => false,
            _ => return Err(spec.usage_error()),
        };
        session.debugger().set_exec_stops(stops).await?;
        return Ok(if stops {
            "the inferior stops each time it executes a program".to_owned()
        } else {
            "the inferior runs on through the programs it executes".to_owned()
        });
    }

    let current = exception_stops(session);
    let filters = microscope_engine::ExceptionStops::filters();

    let (shown, stops) = match arguments {
        [] => (filters.iter().collect::<Vec<_>>(), current),
        [name, choice @ ..] => {
            let filter = filters
                .iter()
                .find(|filter| filter.id == *name)
                .ok_or_else(|| {
                    let names = filters.iter().map(|filter| filter.id).collect::<Vec<_>>();
                    anyhow!(
                        "unknown exception '{name}'; runtimes report {}",
                        names.join(", ")
                    )
                })?;

            let stops = match choice {
                [] => set_exception_stop(session, filter.id, true).await?,
                [choice @ ("on" | "off")] => {
                    set_exception_stop(session, filter.id, *choice == "on").await?
                }
                [type_filter] if filter.id == "python-raised" => {
                    let normalized = if *type_filter == "all" {
                        "*"
                    } else {
                        *type_filter
                    };
                    set_exception_stop_with_filter(
                        session,
                        filter.id,
                        true,
                        Some(std::sync::Arc::from(normalized)),
                    )
                    .await?
                }
                _ => return Err(spec.usage_error()),
            };

            (vec![filter], stops)
        }
    };

    let width = shown
        .iter()
        .map(|filter| filter.id.len())
        .max()
        .unwrap_or(0);

    let mut out = shown
        .iter()
        .map(|filter| {
            let state = if stops.stops(filter.id) {
                if filter.id == "python-raised"
                    && let Some(type_filter) = stops.raised_filter()
                {
                    format!("on ({type_filter})")
                } else {
                    "on".to_owned()
                }
            } else {
                "off".to_owned()
            };
            format!("{:width$}  {:3}  {}", filter.id, state, filter.label)
        })
        .collect::<Vec<_>>()
        .join("\n");

    if shown.iter().any(|filter| filter.id == "rust-panic") && stops.stops("rust-panic") {
        let images = session.loaded_images().await;
        let has_panic = images
            .iter()
            .any(|image| microscope_engine::has_exception_hook(image, "rust-panic"));
        if !has_panic {
            out.push_str(
                "\nwarning: no Rust panic symbol was found in any loaded module; \
                 'catch rust-panic' has 0 armed locations",
            );
        }
    }

    Ok(out)
}
