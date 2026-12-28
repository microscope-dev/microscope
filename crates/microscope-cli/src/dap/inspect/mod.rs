pub(super) mod eval;

use microscope_engine as microscope;

use microscope::{
    ExecutionContext, StackFrame, StopContext, StopReason, UnwindTermination, VariableKind,
};
use serde_json::{Map, Value, json};

use super::handles::Variables;
use super::protocol::{
    ErrorBody, ScopesArguments, StackFrameFormat, StackTraceArguments, ValueFormat,
    VariablesArguments,
};

use super::run::Stop;
use super::session::{Session, error, parse};
use super::values::{self, Options};
use crate::present::{self, Filter, Item, ListError, Listed, Presenter, Window};

const MAX_CHILDREN: u64 = 1024;

const MAX_COMPLETIONS: usize = 1000;

fn thread_name(
    snapshot: &microscope::StateSnapshot,
    context: ExecutionContext,
    stopped: Option<String>,
) -> Result<String, ErrorBody> {
    let Some(thread) = context.as_thread() else {
        return Err(ErrorBody::new(
            "internal: an entry without a task is a thread",
        ));
    };

    let detail = stopped
        .map(|detail| format!(" — {detail}"))
        .unwrap_or_default();

    let listed = snapshot.threads.iter().find(|listed| listed.id == thread);
    let mut within = vec![thread.to_string()];
    within.extend(
        listed
            .into_iter()
            .flat_map(|listed| listed.labels.iter())
            .map(ToString::to_string),
    );
    let within = within.join(", ");

    Ok(listed
        .and_then(|listed| listed.name.as_deref())
        .map_or_else(
            || match within.split_once(", ") {
                Some((_, labels)) => format!("Thread {thread} ({labels}){detail}"),
                None => format!("Thread {thread}{detail}"),
            },
            |name| format!("{name} ({within}){detail}"),
        ))
}

const FOCUSED_REGARDLESS: [&str; 3] = ["breakpoint", "step", "function breakpoint"];

impl Session {
    pub(super) async fn threads(&mut self) -> Result<Value, ErrorBody> {
        if let Some(stop) = self.stop().cloned()
            && let Some(threads) = self.task_threads(&stop).await?
        {
            return Ok(json!({"threads": threads}));
        }

        let handle = self.target_handle().ok();
        let snapshot = match &handle {
            Some(handle) => Some(handle.snapshot().await.map_err(error)?),
            None => None,
        };

        let mut threads = Vec::new();

        if let Some(snapshot) = &snapshot {
            for thread in snapshot.threads.iter() {
                let stopped = match &thread.state {
                    microscope::ThreadState::Stopped {
                        reason: Some(reason),
                    } if self.stop().is_some() => Some(self.stopped_detail(reason)),
                    _ => None,
                };

                let context = ExecutionContext::Thread(thread.id);
                threads.push(json!({
                    "id": self.thread_ids.id(context)?,
                    "name": thread_name(snapshot, context, stopped)?,
                    "kind": "thread",
                }));
            }
        }

        if !threads.is_empty() {
            return Ok(json!({"threads": threads}));
        }

        let name = handle.map_or_else(
            || "program".to_owned(),
            |handle| {
                handle.executable().file_name().map_or_else(
                    || handle.executable().display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                )
            },
        );

        Ok(json!({"threads": [{"id": 1, "name": name}]}))
    }

    async fn task_threads(&mut self, stop: &Stop) -> Result<Option<Vec<Value>>, ErrorBody> {
        let Some(listing) = self.thread_listing().filter(|listing| listing.tasks) else {
            return Ok(None);
        };

        let handle = self.target_handle()?;

        let mut tasks = present::tasks::list_tasks(&handle, !listing.runtime_tasks)
            .await
            .map_err(error)?
            .tasks;
        if let ExecutionContext::Task(stopped) = stop.context
            && !tasks.iter().any(|task| task.id == stopped)
        {
            tasks = present::tasks::list_tasks(&handle, false)
                .await
                .map_err(error)?
                .tasks;
        }

        if tasks.is_empty() {
            return Ok(None);
        }

        let _ = self.forget_tasks(&tasks).await;
        self.stackless = tasks
            .iter()
            .filter(|task| task.stackless)
            .map(|task| task.id)
            .collect();
        let snapshot = handle.snapshot().await.map_err(error)?;
        let stopped = |thread: microscope::ThreadId| {
            snapshot
                .threads
                .iter()
                .find(|listed| listed.id == thread)
                .and_then(|listed| match &listed.state {
                    microscope::ThreadState::Stopped { reason } => reason.clone(),
                    microscope::ThreadState::Running => None,
                })
        };

        let mut entries = tasks
            .iter()
            .filter(|task| {
                present::tasks::is_visible(task, listing.runtime_tasks, Some(stop.context))
            })
            .map(|task| {
                let context = ExecutionContext::Task(task.id);
                (
                    present::tasks::context_rank(
                        context,
                        stop.context,
                        task.thread.is_some(),
                        task.internal,
                    ),
                    Some(task),
                    context,
                )
            })
            .collect::<Vec<_>>();

        for thread in snapshot.threads.iter() {
            let runs_task = matches!(
                thread.activity,
                Some(microscope::ThreadActivity::Task { .. })
            );
            let own = matches!(thread.activity, Some(microscope::ThreadActivity::Outside));
            if !runs_task && (own || stopped(thread.id).is_some()) {
                let context = ExecutionContext::Thread(thread.id);
                entries.push((
                    present::tasks::context_rank(context, stop.context, true, false),
                    None,
                    context,
                ));
            }
        }

        entries.sort_by_key(|(rank, _, _)| *rank);
        let omitted = entries.len().saturating_sub(listing.max_tasks);
        entries.truncate(listing.max_tasks);

        let mut threads = Vec::with_capacity(entries.len() + 1);
        for (_, task, context) in entries {
            let thread = task.map_or_else(|| context.as_thread(), |task| task.thread);
            let reason = thread
                .and_then(stopped)
                .map(|reason| self.stopped_detail(&reason));
            let name = match task {
                Some(task) => self.task_name(stop, task, reason).await,
                None => thread_name(&snapshot, context, reason)?,
            };

            // Not DAP, which other clients ignore: microscope web lists tasks in their own pane.
            let kind = if task.is_some() { "task" } else { "thread" };
            threads.push(json!({"id": self.thread_ids.id(context)?, "name": name, "kind": kind}));
        }

        if let Some(task) = tasks.first().filter(|_| omitted > 0) {
            let noun = format!("more {}", task.noun);
            threads.push(json!({
                "id": self.thread_ids.placeholder()?,
                "name": format!(
                    "{} not shown; maxTasks lists {}",
                    crate::present::format::plural(omitted as u64, &noun),
                    listing.max_tasks
                ),
            }));
        }

        Ok(Some(threads))
    }

    async fn task_name(
        &mut self,
        stop: &Stop,
        task: &microscope::TaskSnapshot,
        stopped: Option<String>,
    ) -> String {
        if task.stackless {
            let what = task.detail.as_deref().unwrap_or(task.noun);
            let callback = task
                .resume
                .as_ref()
                .and_then(|resume| {
                    let function = resume.function.as_deref()?;
                    Some(resume.recorded.as_ref().map_or_else(
                        || format!(" — callback {function}"),
                        |place| format!(" — callback {function} at {}:{}", place.path, place.line),
                    ))
                })
                .unwrap_or_default();
            let labels = crate::present::format::task_labels(task)
                .map(|labels| format!(" {labels}"))
                .unwrap_or_default();
            return format!("[{}] {what}{callback}{labels}", task.id.number);
        }
        let place = self
            .backtrace(stop, ExecutionContext::Task(task.id))
            .await
            .ok()
            .and_then(|trace| crate::present::format::task_function(task, &trace))
            .unwrap_or_else(|| "?".to_owned());
        let detail = stopped
            .or_else(|| task.detail.as_deref().map(str::to_owned))
            .map(|detail| format!(" — {detail}"))
            .unwrap_or_default();
        let labels = crate::present::format::task_labels(task)
            .map(|labels| format!(" {labels}"))
            .unwrap_or_default();
        let thread = task
            .thread
            .map(|thread| format!(" (thread {thread})"))
            .unwrap_or_default();

        format!("[{}] {place}{detail}{labels}{thread}", task.id.number)
    }

    fn stopped_detail(&self, reason: &StopReason) -> String {
        match reason {
            StopReason::Breakpoint { hits, .. } => {
                let (ids, _) = self.breakpoints.hit(hits);
                let ids = ids.iter().map(ToString::to_string).collect::<Vec<_>>();
                format!("at breakpoint {}", ids.join(", "))
            }
            StopReason::Watchpoint { hits } => {
                let ids = self.data.hit(hits);
                let ids = ids.iter().map(ToString::to_string).collect::<Vec<_>>();
                format!("at data breakpoint {}", ids.join(", "))
            }
            other => format!("stopped: {}", super::session::stop_kind(other)),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "each frame's labels and hints, in order"
    )]
    pub(super) async fn stack_trace(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<StackTraceArguments>(arguments, "stackTrace arguments")?;
        let stop = self.current_stop()?;
        let context = self.thread_ids.context(arguments.thread_id)?;
        if let ExecutionContext::Task(task) = context
            && self.stackless.contains(&task)
        {
            return Ok(json!({"stackFrames": [], "totalFrames": 0}));
        }
        let trace = self.backtrace(&stop, context).await?;

        let switches = trace
            .frames
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a.segment != b.segment));
        let mut entries = Vec::with_capacity(trace.frames.len() + 2);
        let mut segment = None;
        let iterators = trace.loop_iterators();

        for (frame, iterates) in trace.frames.iter().zip(iterators) {
            if switches && segment != Some(frame.segment) {
                segment = Some(frame.segment);
                entries.push(Err(
                    crate::present::format::stack_label(frame.segment).to_owned()
                ));
            }

            for note in trace
                .unfollowed
                .iter()
                .filter(|note| note.driver == frame.id)
            {
                entries.push(Err(format!(
                    "<{}>",
                    crate::present::frames::unfollowed(note, "the next frame")
                )));
            }

            entries.push(Ok((frame, iterates)));
        }

        if trace.termination != UnwindTermination::Complete {
            entries.push(Err(format!("<backtrace stopped: {}>", trace.termination)));
        }

        let total = entries.len();
        let start = usize::try_from(arguments.start_frame.unwrap_or(0)).unwrap_or(0);
        let levels = arguments
            .levels
            .and_then(|levels| usize::try_from(levels).ok())
            .filter(|levels| *levels != 0)
            .unwrap_or(usize::MAX);
        let format = arguments.format.unwrap_or_default();
        let mut frames = Vec::new();

        for entry in entries.into_iter().skip(start).take(levels) {
            let (frame, iterates) = match entry {
                Ok(entry) => entry,
                Err(label) => {
                    frames.push(json!({
                        "id": self.references.label()?,
                        "name": label,
                        "line": 0,
                        "column": 0,
                        "presentationHint": "label",
                    }));
                    continue;
                }
            };

            let mut body = self.stack_frame(stop.id, context, frame).await?;

            if context == stop.context
                && frame.id < stop.selected
                && let Some(object) = body.as_object_mut()
            {
                object.insert("presentationHint".into(), "subtle".into());
                if let Some(source) = object.get_mut("source").and_then(Value::as_object_mut) {
                    if FOCUSED_REGARDLESS.contains(&stop.told) {
                        object.remove("source");
                    } else {
                        source.insert("presentationHint".into(), "deemphasize".into());
                    }
                }
            }

            if let Some(level) = iterates
                && let Some(object) = body.as_object_mut()
            {
                let name = format!(
                    "{} [iterator of #{level}'s loop]",
                    object
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                );
                object.insert("name".into(), name.into());
                object.insert("presentationHint".into(), "subtle".into());
            }

            self.decorate(
                &mut body,
                frame,
                &format,
                StopContext {
                    stop: stop.id,
                    execution: context,
                    frame: frame.id,
                },
            )
            .await;
            frames.push(body);
        }

        Ok(json!({"stackFrames": frames, "totalFrames": total}))
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "the body is a JSON object built here, and indexing an object by key inserts"
    )]
    async fn stack_frame(
        &mut self,
        stop: microscope::StopId,
        execution: ExecutionContext,
        frame: &StackFrame,
    ) -> Result<Value, ErrorBody> {
        let id = self.references.frame(StopContext {
            stop,
            execution,
            frame: frame.id,
        })?;
        let image = match frame.module {
            Some(module) => self.image(module).await,
            None => None,
        };

        let mut name = crate::present::frames::name(frame, image.as_deref());

        match frame.kind {
            microscope::FrameKind::Inline => name.push_str(" [inlined]"),
            microscope::FrameKind::TailCall => name.push_str(" [tail call]"),
            microscope::FrameKind::Async { .. } => name.insert_str(0, "async "),
            microscope::FrameKind::Physical
            | microscope::FrameKind::Signal
            | microscope::FrameKind::Awaited { .. }
            | microscope::FrameKind::Interpreted { .. } => {}
        }

        let mut body = json!({
            "id": id,
            "name": name,
            "line": 0,
            "column": 0,
        });

        if let Some(address) = frame.instruction {
            body["instructionPointerReference"] = format!("{address:#x}").into();
        }

        if let Some(module) = frame.module {
            body["moduleId"] = module.get().to_string().into();
        }

        match crate::present::frames::place(frame, image.as_deref()) {
            Some(place) => {
                let names_file = frame
                    .recorded
                    .as_ref()
                    .and_then(|recorded| recorded.place.as_ref())
                    .is_none_or(microscope::RecordedPlace::names_file);
                body["source"] = if names_file {
                    super::sources::source_json(&self.local_path(&place.path))
                } else {
                    json!({
                        "name": place.path.display().to_string(),
                        "presentationHint": "deemphasize",
                    })
                };
                body["line"] = self.line_to_client(place.line).into();
                body["column"] = place
                    .column
                    .map_or(0, |column| self.column_to_client(column))
                    .into();
            }
            None => body["presentationHint"] = "subtle".into(),
        }

        if frame.role != microscope::CodeRole::Ordinary {
            body["presentationHint"] = "subtle".into();
        }

        Ok(body)
    }

    async fn decorate(
        &mut self,
        body: &mut Value,
        frame: &StackFrame,
        format: &StackFrameFormat,
        context: StopContext,
    ) {
        let mut name = body["name"].as_str().unwrap_or_default().to_owned();

        if format.parameters == Some(true) {
            let names = format.parameter_names.unwrap_or(true);
            let types = format.parameter_types.unwrap_or(false);
            let values = format.parameter_values.unwrap_or(true);
            let hex = format.hex.unwrap_or(self.display.hex);

            let parameters = self.frame_variables(context).await.map_or_else(
                |_| Vec::new(),
                |snapshot| {
                    snapshot
                        .variables
                        .iter()
                        .filter(|variable| variable.kind == VariableKind::Parameter)
                        .map(|variable| {
                            let mut text = String::new();
                            if types {
                                text.push_str(
                                    variable.type_info.as_ref().map_or("?", |info| &info.name),
                                );
                                text.push(' ');
                            }

                            if names {
                                text.push_str(&variable.name);
                            }

                            if values {
                                if names {
                                    text.push_str(" = ");
                                }

                                text.push_str(&present::text(
                                    variable.type_info.as_ref(),
                                    &variable.state,
                                    hex,
                                ));
                            }

                            text.trim().to_owned()
                        })
                        .collect::<Vec<_>>()
                },
            );
            name = format!("{name}({})", parameters.join(", "));
        }

        if format.line == Some(true) && body["line"].as_u64().is_some_and(|line| line != 0) {
            name = format!("{name} Line {}", body["line"]);
        }

        if format.module == Some(true)
            && let Some(module) = frame.module
            && let Some(image) = self.image(module).await
            && let Some(file) = image.path().file_name()
        {
            name = format!("{name} [{}]", file.to_string_lossy());
        }

        body["name"] = name.into();
    }

    fn scope_first_line(frame: &StackFrame) -> Option<u64> {
        if let Some(first_line) = frame
            .recorded
            .as_ref()
            .and_then(|recorded| recorded.first_line)
            .filter(|&line| line > 0)
        {
            return Some(u64::from(first_line));
        }
        let declaration = frame.function.as_ref()?.declaration.as_ref()?;
        if let Some(source) = frame.source.as_ref()
            && declaration.file != source.file
        {
            return None;
        }
        let line = declaration.line.get();
        (line > 0).then_some(line)
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "the body is a JSON object built here, and indexing an object by key inserts"
    )]
    pub(super) async fn scopes(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<ScopesArguments>(arguments, "scopes arguments")?;
        let context = self.frame_context(arguments.frame_id)?;
        let mut scopes = Vec::new();
        let frame = self.frame_of(context).await;
        let scope_line = frame.as_ref().and_then(Self::scope_first_line);

        let mut has_global_scope = false;
        match self.frame_variables(context).await {
            Ok(snapshot) => {
                let count = |kind| {
                    snapshot
                        .variables
                        .iter()
                        .filter(|variable| {
                            !crate::present::value::is_unbound(variable)
                                && present::in_scope(kind, variable.kind)
                        })
                        .count()
                };

                for (kind, name) in present::SCOPES {
                    let variables = count(kind);
                    if variables == 0 && kind != VariableKind::Local {
                        continue;
                    }
                    if kind == VariableKind::Global {
                        has_global_scope = true;
                    }
                    let reference = self
                        .references
                        .variables(Variables::Scope { context, kind })?;
                    let mut scope = json!({
                        "name": name,
                        "variablesReference": reference,
                        "namedVariables": variables,
                        "expensive": false,
                    });
                    if let Some(line) = scope_line {
                        scope["line"] = self.line_to_client(line).into();
                    }
                    let hint = match kind {
                        VariableKind::Parameter => Some("arguments"),
                        VariableKind::Local => Some("locals"),
                        _ => None,
                    };
                    if let Some(hint) = hint {
                        scope["presentationHint"] = hint.into();
                    }
                    scopes.push(scope);
                }
            }
            Err(error) => scopes.push(json!({
                "name": format!("No variables: {}", error.format),
                "variablesReference": 0,
                "expensive": false,
            })),
        }

        let is_python = frame
            .as_ref()
            .and_then(|f| f.recorded.as_ref())
            .is_some_and(|r| r.language == microscope::SourceLanguage::Python);
        if !has_global_scope && is_python {
            let reference = self
                .references
                .variables(Variables::InterpretedGlobals { context })?;
            scopes.push(
                json!({"name": "Globals", "variablesReference": reference, "expensive": true}),
            );
        }

        if let Some((module, file)) = frame
            .as_ref()
            .and_then(|frame| Some((frame.module?, frame.source.as_ref()?.file)))
        {
            let reference = self.references.variables(Variables::Statics {
                context,
                module,
                file,
            })?;
            scopes.push(json!({
                "name": "Statics",
                "variablesReference": reference,
                "expensive": true,
            }));
        }

        if frame.is_none_or(|frame| frame.kind.has_registers()) {
            let reference = self
                .references
                .variables(Variables::Registers { context })?;
            scopes.push(json!({
                "name": "Registers",
                "presentationHint": "registers",
                "variablesReference": reference,
                "expensive": true,
            }));
        }

        Ok(json!({"scopes": scopes}))
    }

    pub(super) fn frame_context(&self, frame: i64) -> Result<StopContext, ErrorBody> {
        self.current_stop()?;
        self.references
            .frame_context(frame)
            .ok_or_else(|| stale("frame", frame))
    }

    pub(super) async fn variables_request(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<VariablesArguments>(arguments, "variables arguments")?;
        self.current_stop()?;
        let variables = self
            .references
            .variables_of(arguments.variables_reference)
            .cloned()
            .ok_or_else(|| stale("variables", arguments.variables_reference))?;
        let options = self.value_options(arguments.format.as_ref());
        let window = Window {
            start: u64::try_from(arguments.start.unwrap_or(0)).unwrap_or(0),
            count: arguments
                .count
                .and_then(|count| u64::try_from(count).ok())
                .filter(|count| *count != 0)
                .unwrap_or(u64::MAX)
                .min(MAX_CHILDREN),
            filter: match arguments.filter.as_deref() {
                Some("indexed") => Some(Filter::Indexed),
                Some("named") => Some(Filter::Named),
                _ => None,
            },
        };

        let wanted = window.filter.map(|filter| filter == Filter::Indexed);
        if wanted.is_some_and(|wanted| variables.indexed() == Some(!wanted)) {
            return Ok(json!({"variables": []}));
        }

        let list = arguments.variables_reference;
        let context = variables.context();
        let rows = self.rows(variables, window, options).await?;

        for row in &rows {
            if let (Some(name), Some(path)) = (
                row.get("name").and_then(Value::as_str),
                row.get("evaluateName")
                    .and_then(Value::as_str)
                    .and_then(|path| microscope::Expression::parse(path).ok()),
            ) {
                self.references
                    .record_path(list, name.to_owned(), context, path);
            }
        }

        Ok(json!({"variables": rows}))
    }

    async fn rows(
        &mut self,
        variables: Variables,
        window: Window,
        options: Options,
    ) -> Result<Vec<Map<String, Value>>, ErrorBody> {
        let context = variables.context();
        let handle = self.target_handle()?;
        let code = self.code();
        let presenter = presenter(&handle, &code, options);
        let listed = match variables {
            Variables::Scope { context, kind } => {
                return self.scope_rows(context, kind, window, options).await;
            }
            Variables::Registers { context } => {
                let registers = handle.at(context).registers().await.map_err(error)?;
                return Ok(window
                    .slice(registers.registers.iter())
                    .map(|value| {
                        values::register(
                            value,
                            registers.target.byte_order,
                            context.frame == microscope::StackFrameId::INNERMOST,
                        )
                    })
                    .collect());
            }

            Variables::InterpretedGlobals { context } => {
                let snapshot = handle
                    .at(context)
                    .interpreted_globals(microscope::InspectionLimits::default())
                    .await
                    .map_err(error)?;
                let listed = presenter
                    .scope(context, &snapshot, VariableKind::Global, None, window)
                    .await;
                return self.present_all(listed, context, options);
            }
            Variables::Statics {
                context,
                module,
                file,
            } => {
                let image = self
                    .image(module)
                    .await
                    .ok_or_else(|| ErrorBody::new("the frame's module is no longer loaded"))?;
                presenter
                    .statics(context, &image, module, file, window)
                    .await
            }

            Variables::Children {
                context,
                reference,
                path,
                ..
            } => {
                presenter
                    .children(context, reference, path.as_ref(), window)
                    .await
            }

            Variables::Pointee {
                context,
                reference,
                name,
                path,
            } => {
                presenter
                    .pointee(context, reference, &name, path, window)
                    .await
            }

            Variables::Range {
                context,
                expression,
            } => presenter.range(context, &expression, window).await,
        }
        .map_err(list_error)?;

        self.present_all(listed, context, options)
    }

    async fn scope_rows(
        &mut self,
        context: StopContext,
        kind: VariableKind,
        window: Window,
        options: Options,
    ) -> Result<Vec<Map<String, Value>>, ErrorBody> {
        let snapshot = self.frame_variables(context).await?;
        let module = self
            .frame_of(context)
            .await
            .filter(|frame| frame.source.is_some())
            .and_then(|frame| frame.module);
        let handle = self.target_handle()?;
        let code = self.code();
        let listed = presenter(&handle, &code, options)
            .scope(context, &snapshot, kind, module, window)
            .await;

        self.present_all(listed, context, options)
    }

    async fn frame_of(&mut self, context: StopContext) -> Option<StackFrame> {
        let stop = self.current_stop().ok()?;
        let trace = self.backtrace(&stop, context.execution).await.ok()?;
        trace
            .frames
            .iter()
            .find(|frame| frame.id == context.frame)
            .cloned()
    }

    fn present_all(
        &mut self,
        listed: Vec<Listed>,
        context: StopContext,
        options: Options,
    ) -> Result<Vec<Map<String, Value>>, ErrorBody> {
        listed
            .into_iter()
            .map(|entry| match entry {
                Listed::Value(row) => Ok(values::variable(
                    *row,
                    context,
                    options,
                    &mut self.references,
                )?),
                Listed::Truncated(description) => Ok(values::truncation(description)),
            })
            .collect()
    }

    fn present(
        &mut self,
        item: Item<'_>,
        context: StopContext,
        options: Options,
    ) -> Result<Map<String, Value>, ErrorBody> {
        let handle = self.target_handle()?;
        let code = self.code();
        let row = presenter(&handle, &code, options).row(item, context);

        Ok(values::variable(
            row,
            context,
            options,
            &mut self.references,
        )?)
    }

    fn value_options(&self, format: Option<&ValueFormat>) -> Options {
        let support = self.support();
        Options {
            types: support.variable_type,
            memory: support.memory_references,
            drawings: support.drawings,
            hex: format
                .and_then(|format| format.hex)
                .unwrap_or(self.display.hex),
        }
    }
}

fn stale(kind: &str, id: i64) -> ErrorBody {
    ErrorBody::new(format!(
        "{kind} reference {id} is stale: it belongs to an earlier stop, or never existed"
    ))
}

const fn presenter<'a>(
    handle: &'a microscope::DebuggerHandle,
    code: &'a present::Code,
    options: Options,
) -> Presenter<'a> {
    Presenter {
        handle,
        code,
        hex: options.hex,
    }
}

fn list_error(failure: ListError) -> ErrorBody {
    match failure {
        ListError::Debugger(failure) => error(failure),
        ListError::Changed(message) => ErrorBody::new(message),
    }
}
