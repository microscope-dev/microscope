use std::fmt::Write as _;

use anyhow::{Context as _, Result, anyhow, bail};
use microscope_engine::StepRuntime;

use super::super::CommandSession;
use super::super::format::{self, plural};
use super::super::terminal::{Renderer, Role};
use super::super::value;
use super::CommandSpec;
use super::parse::{expression_error, parse_expression};

pub(super) async fn list_modules(session: &CommandSession) -> Result<String> {
    let loaded = match session.debugger().loaded_modules().await {
        Ok(loaded) => loaded,
        Err(microscope_engine::Error::NotRunning) => {
            let image = session.debugger().module_image();
            return Ok(format::modules(
                &[format::ModuleRow {
                    path: std::sync::Arc::new(image.path().to_path_buf()),
                    load_bias: None,
                    image: Some(image),
                }],
                session.renderers.stdout(),
            ));
        }
        Err(error) => return Err(error.into()),
    };

    let mut modules = Vec::with_capacity(loaded.modules.len());

    for record in loaded.modules.iter() {
        modules.push(format::ModuleRow {
            path: std::sync::Arc::clone(&record.path),
            load_bias: Some(record.module.load_bias),
            image: session
                .debugger()
                .loaded_module_image(record.module.id)
                .await
                .ok(),
        });
    }

    Ok(format::modules(&modules, session.renderers.stdout()))
}

pub(super) async fn address(session: &CommandSession, symbol: &str) -> Result<String> {
    let renderer = session.renderers.stdout();
    let (address, pie_note) = match session.debugger().runtime_address(symbol).await {
        Ok(address) => (address.to_string(), false),
        Err(microscope_engine::Error::NotRunning) => {
            let image = session.debugger().module_image();
            let addr = microscope_engine::static_symbol_address(&image, symbol)?.to_string();
            let is_pie = image.address_range().start.get() == 0;
            (addr, is_pie)
        }
        Err(error) => return Err(error.into()),
    };
    let suffix = if pie_note {
        format!(
            " {}",
            renderer.paint(Role::Muted, "(unrelocated PIE offset; rebases on run)")
        )
    } else {
        String::new()
    };
    Ok(format!(
        "{}: {}{suffix}",
        renderer.paint(Role::Name, symbol),
        renderer.paint(Role::Metadata, address)
    ))
}

pub(super) async fn print_locals(
    session: &CommandSession,
    layout: value::Layout,
) -> Result<String> {
    let renderer = session.renderers.stdout();
    let snapshot = session.debugger().variables().await?;

    let visible: Vec<_> = snapshot
        .variables
        .iter()
        .filter(|variable| !value::is_unbound(variable))
        .collect();

    if visible.is_empty() && snapshot.completion.exhaustion().is_none() {
        return Ok("no variables in scope".to_owned());
    }

    if layout.lines != value::Lines::Pretty {
        return Ok(value::variables(&snapshot, renderer));
    }

    let mut lines = Vec::new();
    let mut length = 0;

    for variable in visible {
        if length > value::OUTPUT_LIMIT {
            break;
        }

        let line = match &variable.type_info {
            Some(type_info) => {
                value::expanded(
                    &session.debugger(),
                    type_info,
                    &variable.name,
                    &variable.state,
                    microscope_engine::InspectionLimits::default(),
                    layout,
                    renderer,
                )
                .await?
            }
            None => value::untyped(&variable.name, &variable.state, renderer),
        };

        length += line.len();
        lines.push(line);
    }

    lines.extend(snapshot.completion.exhaustion().map(value::exhaustion));

    Ok(lines.join("\n"))
}

pub(super) async fn print(
    session: &CommandSession,
    text: &str,
    layout: value::Layout,
    renderer: Renderer<'_>,
) -> Result<String> {
    let expression = parse_expression(text)?;
    let evaluation = session
        .debugger()
        .evaluate(&expression)
        .await
        .map_err(|error| expression_error(text, error))?;

    let (inspected, cause) = match evaluation {
        microscope_engine::Evaluation::Range(page) => {
            return Ok(value::range(text, &page, renderer));
        }
        microscope_engine::Evaluation::Value { value, cause } => (value, cause),
        _ => bail!("the evaluation produced an unknown kind of result"),
    };

    let mut output = match &inspected.type_info {
        Some(type_info) => {
            value::expanded(
                &session.debugger(),
                type_info,
                text,
                &inspected.state,
                microscope_engine::InspectionLimits::default().remaining_after(inspected.usage),
                layout,
                renderer,
            )
            .await?
        }
        None => value::untyped(text, &inspected.state, renderer),
    };

    if let Some(cause) = cause
        && cause.text(text) != text
    {
        let _ = write!(
            output,
            " {}",
            renderer.paint(
                Role::Metadata,
                format!("(because of `{}`)", cause.text(text))
            )
        );
    }

    Ok(output)
}

pub(super) async fn call(session: &CommandSession, text: &str) -> Result<String> {
    let result = session.debugger().evaluate_call(text).await?;
    if !result.ok {
        bail!("{}", result.text);
    }

    let renderer = session.renderers.stdout();
    let separator = if result.text.contains('\n') {
        " =\n"
    } else {
        " = "
    };

    Ok(format!(
        "({}) {}{separator}{}",
        renderer.paint(Role::Type, &result.type_name),
        renderer.paint(Role::Name, text),
        renderer.paint(Role::Value, &result.text)
    ))
}

pub(super) async fn explain_view(session: &CommandSession, text: &str) -> Result<String> {
    let expression = parse_expression(text)?;
    let explanation = session
        .debugger()
        .explain_view(&expression)
        .await
        .map_err(|error| expression_error(text, error))?;
    Ok(format::view_explanation(
        text,
        &explanation,
        session.renderers.stdout(),
    ))
}

pub(super) async fn whatis(session: &CommandSession, text: &str) -> Result<String> {
    let type_info = match microscope_engine::Expression::parse(text) {
        Ok(expression) => match session.debugger().expression_type(&expression).await {
            Ok(type_info) => type_info,
            Err(microscope_engine::Error::NotRunning) => {
                let image = session.debugger().module_image();
                microscope_engine::static_type_info(&image, text)?
            }
            Err(error) => return Err(expression_error(text, error)),
        },
        Err(parse_error) => {
            if matches!(
                session.debugger().loaded_modules().await,
                Err(microscope_engine::Error::NotRunning)
            ) {
                let image = session.debugger().module_image();
                microscope_engine::static_type_info(&image, text)?
            } else {
                return Err(expression_error(
                    text,
                    microscope_engine::Error::Expression(parse_error),
                ));
            }
        }
    };
    Ok(format!(
        "type = {}",
        session
            .renderers
            .stdout()
            .paint(Role::Type, &type_info.name)
    ))
}

pub(super) async fn ptype(session: &CommandSession, format: &str, text: &str) -> Result<String> {
    let (show_layout, text) = if format == "o" {
        (true, text.trim())
    } else if let Some(after) = text
        .trim_start()
        .strip_prefix("/o")
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        (true, after.trim())
    } else {
        (false, text)
    };
    if text.is_empty() {
        bail!("usage: ptype [/o] <expression-or-type...>");
    }

    let as_expression = match microscope_engine::Expression::parse(text) {
        Ok(expression) => session.debugger().expression_type(&expression).await,
        Err(error) => Err(microscope_engine::Error::Expression(error)),
    };

    let static_lookup = |image: std::sync::Arc<microscope_engine::ModuleImage>| -> Result<_> {
        match microscope_engine::static_type_info(&image, text) {
            Ok(type_info) => Ok((type_info, vec![image])),
            Err(microscope_engine::Error::SymbolNotFound(_)) => {
                bail!("no type or symbol named '{text}' was found")
            }
            Err(error) => Err(error.into()),
        }
    };

    let (type_info, images) = match as_expression {
        Ok(type_info) => (type_info, module_images(session).await?),
        Err(microscope_engine::Error::NotRunning) => {
            static_lookup(session.debugger().module_image())?
        }
        Err(expression_failure) => {
            let through = microscope_engine::Expression::parse(&format!("*({text}*)null"));
            let found = match through {
                Ok(expression) => session.debugger().expression_type(&expression).await,
                Err(error) => Err(microscope_engine::Error::Expression(error)),
            };
            match found {
                Ok(type_info) => (type_info, module_images(session).await?),
                Err(microscope_engine::Error::NotRunning) => {
                    static_lookup(session.debugger().module_image())?
                }
                Err(_)
                    if matches!(
                        session.debugger().loaded_modules().await,
                        Err(microscope_engine::Error::NotRunning)
                    ) =>
                {
                    static_lookup(session.debugger().module_image())?
                }
                Err(_) => match expression_failure {
                    microscope_engine::Error::SymbolNotFound(_) => {
                        bail!("no type or symbol named '{text}' was found")
                    }
                    other => return Err(expression_error(text, other)),
                },
            }
        }
    };

    Ok(value::type_definition(
        &type_info,
        &images,
        show_layout,
        session.renderers.stdout(),
    ))
}

async fn module_images(
    session: &CommandSession,
) -> Result<Vec<std::sync::Arc<microscope_engine::ModuleImage>>> {
    let modules = session.debugger().loaded_modules().await?;
    let mut images = Vec::new();
    for module in modules.modules.iter() {
        images.push(
            session
                .debugger()
                .loaded_module_image(module.module.id)
                .await?,
        );
    }

    Ok(images)
}

pub(super) async fn set(
    session: &CommandSession,
    text: &str,
    spec: &CommandSpec,
) -> Result<String> {
    if let Some(setting @ ("on" | "off")) = text.strip_prefix("views ").map(str::trim) {
        session.debugger().enable_views(setting == "on").await?;
        return Ok(format!(
            "values show {}",
            if setting == "on" {
                "as their views present them"
            } else {
                "as stored"
            }
        ));
    }

    if let Some(setting @ ("on" | "off")) = text.strip_prefix("runtime-frames ").map(str::trim) {
        session
            .runtime_frames
            .store(setting == "on", std::sync::atomic::Ordering::Relaxed);
        return Ok(if setting == "on" {
            "backtraces show every runtime frame".to_owned()
        } else {
            "backtraces fold runtime frames".to_owned()
        });
    }

    if let Some(setting @ ("on" | "library" | "off")) =
        text.strip_prefix("step-runtime ").map(str::trim)
    {
        let (runtime, says) = match setting {
            "on" => (StepRuntime::Enter, "steps stop in runtime and library code"),
            "library" => (
                StepRuntime::Library,
                "steps stop in library code and pass over runtime code",
            ),
            _ => (
                StepRuntime::Skip,
                "steps pass over runtime and library code",
            ),
        };
        session.debugger().set_step_runtime(runtime).await?;
        return Ok(says.to_owned());
    }

    let text = text.strip_prefix("var ").map_or(text, str::trim);
    let expression = parse_expression(text)?;
    let Some(target) = expression.assignment_target() else {
        return Err(spec.usage_error());
    };

    let evaluation = session
        .debugger()
        .evaluate_with(
            &expression,
            microscope_engine::EvaluationMode::Assign,
            microscope_engine::InspectionLimits::default(),
        )
        .await
        .map_err(|error| expression_error(text, error))?;

    let microscope_engine::Evaluation::Value {
        value: assigned, ..
    } = evaluation
    else {
        bail!("the assignment produced no value");
    };

    let renderer = session.renderers.stdout();

    Ok(match &assigned.type_info {
        Some(type_info) => format!(
            "({}) {} = {}",
            renderer.paint(Role::Type, &type_info.name),
            renderer.paint(Role::Name, target),
            renderer.paint(
                Role::Value,
                value::summary(Some(type_info), &assigned.state)
            )
        ),
        None => value::untyped(target, &assigned.state, renderer),
    })
}

pub(super) async fn views(session: &CommandSession, arguments: &[&str]) -> Result<String> {
    match arguments {
        [] => {
            let mut lines = vec!["values are presented with, in order:".to_owned()];
            {
                let views = session
                    .views
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                lines.extend(
                    views
                        .session
                        .iter()
                        .map(|file| format!("  {} (loaded)", file.name)),
                );
                lines.extend(
                    views
                        .discovered
                        .iter()
                        .map(|file| format!("  {}", file.name)),
                );
            }

            lines.push("  the views each module carries for its own types".to_owned());
            lines.push("  the built-in views".to_owned());
            Ok(lines.join("\n"))
        }
        ["load", paths @ ..] if !paths.is_empty() => {
            let files = paths
                .iter()
                .map(|path| microscope_engine::view_files::read(std::path::Path::new(path)))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| anyhow!(error))?;

            {
                let mut views = session
                    .views
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                views.session.splice(0..0, files.into_iter().rev());
            }

            for warning in session.reload_views().await {
                session.warn(&format!("views: {warning}"));
            }

            Ok(format!(
                "loaded {}",
                plural(paths.len() as u64, "view file")
            ))
        }
        ["clear"] => {
            session
                .views
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .session
                .clear();

            for warning in session.reload_views().await {
                session.warn(&format!("views: {warning}"));
            }

            Ok("forgot the loaded view files".to_owned())
        }
        ["check"] => {
            let check = session.debugger().check_views().await?;
            Ok(format::view_check(&check, session.renderers.stdout()).0)
        }
        ["explain", words @ ..] if !words.is_empty() => {
            let name = words.join(" ");
            let types = session.debugger().explain_type(&name).await?;
            Ok(format::type_views(
                &name,
                &types,
                session.renderers.stdout(),
            ))
        }
        ["record", path, words @ ..] if !words.is_empty() => {
            let text = words.join(" ");
            let expression = parse_expression(&text)?;
            let recordings = session
                .debugger()
                .record_kernels(&expression)
                .await
                .map_err(|error| expression_error(&text, error))?;
            if recordings.is_empty() {
                return Ok(format!("no kernel ran presenting `{text}`"));
            }

            std::fs::write(path, recordings.concat())
                .with_context(|| format!("failed to write {path}"))?;

            Ok(format!(
                "recorded {} to {path}",
                plural(recordings.len() as u64, "kernel run")
            ))
        }
        _ => bail!(
            "usage: views [load <file...>|clear|check|explain <type...>|record <file> <expression>]"
        ),
    }
}

pub(super) async fn globals(session: &CommandSession, filter: Option<&str>) -> Result<String> {
    let page = session
        .debugger()
        .globals(microscope_engine::GlobalVariableQuery {
            filter: filter.map(str::to_owned),
            ..microscope_engine::GlobalVariableQuery::default()
        })
        .await?;
    Ok(format::globals(&page, session.renderers.stdout()))
}
