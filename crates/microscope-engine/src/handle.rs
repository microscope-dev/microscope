use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::backend::{self, ControllerMessage};
use crate::protocol::{self, Request};
use crate::stop_view::{StopContext, StopView};
use crate::{
    AddressDescription, Backtrace, Breakpoint, BreakpointId, BreakpointOptions, BreakpointSpec,
    CatchPhase, Catchpoint, CatchpointId, ColumnNumber, Condition, CoreDumpInfo, DebuggerEvent,
    DereferenceReference, DereferencedValue, Disassembly, DisassemblyQuery, Error, Evaluation,
    EvaluationMode, ExceptionDisposition, ExceptionStops, ExecutionContext, ExecutionId,
    ExecutionLocation, Expression, GlobalVariableId, GlobalVariablePage, GlobalVariableQuery,
    GlobalVariableReference, HitCondition, InferiorState, InspectedValue, InspectionLimits,
    LaunchOptions, LineNumber, LoadedModule, LoadedModuleSnapshot, LogMessage, MemoryRead,
    MemoryReadCompletion, ModuleId, ModuleImage, Numbers, ProcessId, RegisterSnapshot, Renderer,
    Result, ResumeScope, SignalPolicy, SourceContext, SourceFile, SourceLine, SourceLocation,
    SourcePathMap, StackFrame, StackFrameId, StateSnapshot, StepKind, StepSkips, StepTarget,
    StopId, StopReason, StoppedSelection, TaskCursor, TaskPage, TypeInfo, TypeViews,
    ValueChildPage, ValueChildQuery, ValueChildrenReference, Variable, VariableQuery,
    VariableSnapshot, ViewCheck, ViewExplanation, ViewFileError, VirtualAddress, VisualizerInputs,
    VisualizerReference, WatchAccess, WatchTarget, Watchpoint, WatchpointCapabilities,
    WatchpointId, WatchpointOptions, WatchpointSpec, execution_end, syscalls, view, view_files,
};

#[derive(Clone)]
pub struct DebuggerHandle {
    pub(crate) program: watch::Receiver<Arc<ModuleImage>>,

    pub(crate) launched: Arc<PathBuf>,
    pub(crate) core_dump: Option<Arc<CoreDumpInfo>>,
    pub(crate) source_paths: Arc<SourcePathMap>,
    #[doc(hidden)]
    pub requests: mpsc::Sender<ControllerMessage>,
    pub(crate) events: broadcast::Sender<DebuggerEvent>,
}

impl DebuggerHandle {
    #[must_use]
    pub fn with_source_paths(mut self, source_paths: SourcePathMap) -> Self {
        self.source_paths = Arc::new(source_paths);
        self
    }

    #[must_use]
    pub fn executable(&self) -> PathBuf {
        self.program.borrow().path().to_owned()
    }

    #[must_use]
    pub fn launched(&self) -> &Path {
        &self.launched
    }

    #[must_use]
    pub fn module_image(&self) -> Arc<ModuleImage> {
        Arc::clone(&self.program.borrow())
    }

    #[must_use]
    pub fn target(&self) -> crate::TargetDescription {
        self.program.borrow().target()
    }

    #[must_use]
    pub fn target_os(&self) -> crate::TargetOs {
        self.target().os
    }

    #[must_use]
    pub const fn core_dump(&self) -> Option<&Arc<CoreDumpInfo>> {
        self.core_dump.as_ref()
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<DebuggerEvent> {
        self.events.subscribe()
    }

    pub async fn add_breakpoint(&self, spec: BreakpointSpec) -> Result<Breakpoint> {
        self.add_breakpoint_with(spec, BreakpointOptions::default())
            .await
    }

    pub async fn add_breakpoint_with(
        &self,
        spec: BreakpointSpec,
        options: BreakpointOptions,
    ) -> Result<Breakpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::AddBreakpoint {
                spec,
                options: Box::new(options),
                reply,
            })
        })
        .await
    }

    pub async fn add_breakpoint_with_hit_condition(
        &self,
        spec: BreakpointSpec,
        hit_condition: HitCondition,
    ) -> Result<Breakpoint> {
        self.add_breakpoint_with(
            spec,
            BreakpointOptions {
                hit_condition: Some(hit_condition),
                ..BreakpointOptions::default()
            },
        )
        .await
    }

    pub async fn set_breakpoint_hit_condition(
        &self,
        id: BreakpointId,
        hit_condition: Option<HitCondition>,
    ) -> Result<Breakpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::SetBreakpointHitCondition {
                id,
                hit_condition,
                reply,
            })
        })
        .await
    }

    pub async fn set_breakpoint_condition(
        &self,
        id: BreakpointId,
        condition: Option<Condition>,
    ) -> Result<Breakpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::SetBreakpointCondition {
                id,
                condition,
                reply,
            })
        })
        .await
    }

    pub async fn set_breakpoint_log_message(
        &self,
        id: BreakpointId,
        log_message: Option<LogMessage>,
    ) -> Result<Breakpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::SetBreakpointLogMessage {
                id,
                log_message,
                reply,
            })
        })
        .await
    }

    pub async fn set_breakpoint_enabled(
        &self,
        id: BreakpointId,
        enabled: bool,
    ) -> Result<Breakpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::SetBreakpointEnabled { id, enabled, reply })
        })
        .await
    }

    pub async fn remove_breakpoint(&self, id: BreakpointId) -> Result<Breakpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::RemoveBreakpoint { id, reply })
        })
        .await
    }

    pub async fn remove_all_breakpoints(&self) -> Result<Arc<[Breakpoint]>> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::RemoveAllBreakpoints { reply })
        })
        .await
    }

    #[must_use]
    pub fn watchpoint_capabilities(&self) -> WatchpointCapabilities {
        backend::watchpoint_capabilities()
    }

    pub async fn resolve_watch_target(&self, expression: &Expression) -> Result<WatchTarget> {
        self.selected()
            .await?
            .resolve_watch_target(expression)
            .await
    }

    pub async fn add_watchpoint(
        &self,
        spec: WatchpointSpec,
        access: WatchAccess,
    ) -> Result<Watchpoint> {
        self.add_watchpoint_with(spec, access, WatchpointOptions::default())
            .await
    }

    pub async fn add_watchpoint_with(
        &self,
        spec: WatchpointSpec,
        access: WatchAccess,
        options: WatchpointOptions,
    ) -> Result<Watchpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::AddWatchpoint {
                spec,
                access,
                options,
                reply,
            })
        })
        .await
    }

    pub async fn watch(&self, expression: &Expression, access: WatchAccess) -> Result<Watchpoint> {
        self.watch_with(expression, access, WatchpointOptions::default())
            .await
    }

    pub async fn watch_with(
        &self,
        expression: &Expression,
        access: WatchAccess,
        options: WatchpointOptions,
    ) -> Result<Watchpoint> {
        let target = self.resolve_watch_target(expression).await?;
        self.add_watchpoint_with(WatchpointSpec::Target(Box::new(target)), access, options)
            .await
    }

    pub async fn set_watchpoint_hit_condition(
        &self,
        id: WatchpointId,
        hit_condition: Option<HitCondition>,
    ) -> Result<Watchpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::SetWatchpointHitCondition {
                id,
                hit_condition,
                reply,
            })
        })
        .await
    }

    pub async fn set_watchpoint_condition(
        &self,
        id: WatchpointId,
        condition: Option<Condition>,
    ) -> Result<Watchpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::SetWatchpointCondition {
                id,
                condition,
                reply,
            })
        })
        .await
    }

    pub async fn set_watchpoint_enabled(
        &self,
        id: WatchpointId,
        enabled: bool,
    ) -> Result<Watchpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::SetWatchpointEnabled { id, enabled, reply })
        })
        .await
    }

    pub async fn remove_watchpoint(&self, id: WatchpointId) -> Result<Watchpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::RemoveWatchpoint { id, reply })
        })
        .await
    }

    pub async fn add_catchpoint(
        &self,
        calls: Arc<[syscalls::SyscallId]>,
        phase: CatchPhase,
        condition: Option<Condition>,
    ) -> Result<Catchpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::AddCatchpoint {
                calls,
                phase,
                condition,
                reply,
            })
        })
        .await
    }

    pub async fn remove_catchpoint(&self, id: CatchpointId) -> Result<Catchpoint> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::RemoveCatchpoint { id, reply })
        })
        .await
    }

    pub async fn remove_all_watchpoints(&self) -> Result<Arc<[Watchpoint]>> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::RemoveAllWatchpoints { reply })
        })
        .await
    }

    pub async fn signal_policy(&self, signal: u64) -> Result<SignalPolicy> {
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::SignalPolicy { signal, reply })
        })
        .await
    }

    pub async fn set_signal_policy(
        &self,
        signal: u64,
        policy: SignalPolicy,
    ) -> Result<SignalPolicy> {
        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SetSignalPolicy {
                signal,
                policy,
                reply,
            })
        })
        .await
    }

    pub async fn set_exception_stops(&self, stops: ExceptionStops) -> Result<ExceptionStops> {
        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SetExceptionStops { stops, reply })
        })
        .await
    }

    pub async fn set_exec_stops(&self, stops: bool) -> Result<bool> {
        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SetExecStops { stops, reply })
        })
        .await
    }

    pub async fn kill(&self) -> Result<()> {
        self.request(|reply| Request::Control(protocol::ControlRequest::Kill { reply }))
            .await
    }

    pub async fn terminate(&self) -> Result<()> {
        self.request(|reply| Request::Control(protocol::ControlRequest::Terminate { reply }))
            .await
    }

    pub async fn launch(&self) -> Result<ExecutionId> {
        self.launch_with(LaunchOptions::default()).await
    }

    pub async fn launch_with(&self, options: LaunchOptions) -> Result<ExecutionId> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Launch {
                options: Box::new(options),
                reply,
            })
        })
        .await
    }

    pub async fn launch_by_exec(
        &self,
        process_id: ProcessId,
        stop_at_entry: bool,
        release: impl FnOnce() + Send + 'static,
    ) -> Result<ExecutionId> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::LaunchByExec {
                process_id,
                stop_at_entry,
                release: Box::new(release),
                reply,
            })
        })
        .await
    }

    pub async fn attach_process(&self, process_id: ProcessId) -> Result<StopId> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Attach {
                process_id,
                observe: false,
                reply,
            })
        })
        .await
    }

    pub async fn observe_process(&self, process_id: ProcessId) -> Result<StopId> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Attach {
                process_id,
                observe: true,
                reply,
            })
        })
        .await
    }

    pub async fn run(&self) -> Result<StopReason> {
        self.run_with(LaunchOptions::default()).await
    }

    pub async fn run_with(&self, options: LaunchOptions) -> Result<StopReason> {
        let mut events = self.subscribe();
        let execution = self.launch_with(options).await?;

        self.wait_for_execution(&mut events, execution).await
    }

    pub async fn continue_execution(
        &self,
        stop_id: StopId,
        scope: ResumeScope,
        exception: ExceptionDisposition,
    ) -> Result<ExecutionId> {
        let process_id = match scope {
            ResumeScope::Process(process_id) => process_id,
            ResumeScope::Thread(_) => self.stopped_selection().await?.process,
        };

        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Continue {
                process_id,
                stop_id,
                scope,
                exception,
                reply,
            })
        })
        .await
    }

    pub async fn resume(&self) -> Result<StopReason> {
        self.resume_with_exception(ExceptionDisposition::Pass).await
    }

    pub async fn resume_with_exception(
        &self,
        exception: ExceptionDisposition,
    ) -> Result<StopReason> {
        let selection = self.stopped_selection().await?;
        let mut events = self.subscribe();
        let execution = self
            .continue_execution(
                selection.stop,
                ResumeScope::Process(selection.process),
                exception,
            )
            .await?;

        self.wait_for_execution(&mut events, execution).await
    }

    pub async fn start_step(
        &self,
        stop_id: StopId,
        context: impl Into<ExecutionContext>,
        frame: StackFrameId,
        kind: StepKind,
        scope: ResumeScope,
        exception: ExceptionDisposition,
    ) -> Result<ExecutionId> {
        let process_id = self.stopped_selection().await?.process;
        let context = context.into();

        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Step {
                process_id,
                stop_id,
                context,
                frame,
                kind,
                call: None,
                scope,
                exception,
                reply,
            })
        })
        .await
    }

    pub async fn start_step_into(
        &self,
        stop_id: StopId,
        context: impl Into<ExecutionContext>,
        call: VirtualAddress,
        scope: ResumeScope,
        exception: ExceptionDisposition,
    ) -> Result<ExecutionId> {
        let process_id = self.stopped_selection().await?.process;
        let context = context.into();

        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Step {
                process_id,
                stop_id,
                context,
                frame: StackFrameId::INNERMOST,
                kind: StepKind::IntoSource,
                call: Some(call),
                scope,
                exception,
                reply,
            })
        })
        .await
    }

    pub async fn step_into(&self, call: VirtualAddress) -> Result<StopReason> {
        let selection = self.stopped_selection().await?;
        let mut events = self.subscribe();
        let execution = self
            .start_step_into(
                selection.stop,
                selection.execution,
                call,
                ResumeScope::Process(selection.process),
                ExceptionDisposition::Pass,
            )
            .await?;
        self.wait_for_execution(&mut events, execution).await
    }

    pub async fn step_targets(&self) -> Result<Arc<[StepTarget]>> {
        self.selected().await?.step_targets().await
    }

    pub async fn step(&self, kind: StepKind) -> Result<StopReason> {
        let selection = self.stopped_selection().await?;
        let frame = if kind == StepKind::Out || selection.interpreted {
            selection.frame
        } else {
            StackFrameId::INNERMOST
        };

        let mut events = self.subscribe();
        let execution = self
            .start_step(
                selection.stop,
                selection.execution,
                frame,
                kind,
                ResumeScope::Process(selection.process),
                ExceptionDisposition::Pass,
            )
            .await?;

        self.wait_for_execution(&mut events, execution).await
    }

    pub async fn advance(&self, spec: BreakpointSpec) -> Result<StopReason> {
        let selection = self.stopped_selection().await?;
        let mut events = self.subscribe();
        let execution = self
            .start_advance(
                selection.stop,
                selection.execution,
                selection.frame,
                spec,
                ResumeScope::Process(selection.process),
                ExceptionDisposition::Pass,
            )
            .await?;

        self.wait_for_execution(&mut events, execution).await
    }

    pub async fn start_advance(
        &self,
        stop_id: StopId,
        context: impl Into<ExecutionContext>,
        frame: StackFrameId,
        spec: BreakpointSpec,
        scope: ResumeScope,
        exception: ExceptionDisposition,
    ) -> Result<ExecutionId> {
        let process_id = self.stopped_selection().await?.process;
        let context = context.into();

        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Advance {
                process_id,
                stop_id,
                context,
                frame,
                spec,
                scope,
                exception,
                reply,
            })
        })
        .await
    }

    pub async fn start_jump(
        &self,
        stop_id: StopId,
        context: impl Into<ExecutionContext>,
        spec: BreakpointSpec,
    ) -> Result<ExecutionId> {
        let process_id = self.stopped_selection().await?.process;
        let context = context.into();

        self.request(|reply| {
            Request::Control(protocol::ControlRequest::Jump {
                process_id,
                stop_id,
                context,
                spec,
                reply,
            })
        })
        .await
    }

    pub async fn jump(&self, spec: BreakpointSpec) -> Result<StopReason> {
        let selection = self.stopped_selection().await?;
        let mut events = self.subscribe();
        let execution = self
            .start_jump(selection.stop, selection.execution, spec)
            .await?;
        self.wait_for_execution(&mut events, execution).await
    }

    pub async fn pause(&self) -> Result<StopReason> {
        if self.core_dump.is_some() {
            return Err(Error::PostMortemTarget);
        }

        let snapshot = self.snapshot().await?;
        let InferiorState::Running { process_id, .. } = snapshot.inferior else {
            return Err(if snapshot.inferior.live_process().is_none() {
                Error::NotRunning
            } else {
                Error::AlreadyStopped
            });
        };

        let mut events = self.subscribe();
        let execution = self
            .request(|reply| {
                Request::Control(protocol::ControlRequest::Pause { process_id, reply })
            })
            .await?;

        self.wait_for_execution(&mut events, execution).await
    }

    pub async fn read_memory(
        &self,
        address: VirtualAddress,
        byte_count: u64,
    ) -> Result<MemoryRead> {
        let stop = self.stopped_selection().await?.stop;
        self.read_memory_at(stop, address, byte_count).await
    }

    pub async fn read_memory_at(
        &self,
        stop: StopId,
        address: VirtualAddress,
        byte_count: u64,
    ) -> Result<MemoryRead> {
        let selection = self.stopped_selection().await?;

        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::ReadMemory {
                process_id: selection.process,
                stop_id: stop,
                address,
                byte_count,
                reply,
            })
        })
        .await
    }

    pub async fn read_word(&self, address: VirtualAddress) -> Result<u64> {
        let read = self.read_memory(address, 8).await?;
        match read.completion {
            MemoryReadCompletion::Complete => {
                let word = read
                    .bytes
                    .as_ref()
                    .first_chunk::<8>()
                    .ok_or_else(|| Error::internal("a complete read has 8 bytes"))?;
                Ok(u64::from_le_bytes(*word))
            }
            MemoryReadCompletion::Incomplete { next_address, .. } => {
                Err(Error::MemoryNotReadable(next_address))
            }
        }
    }

    pub async fn write_word(&self, address: VirtualAddress, value: u64) -> Result<()> {
        let written = self.write_memory(address, &value.to_le_bytes()).await?;
        if written < 8 {
            return Err(Error::MemoryNotWritable(VirtualAddress::new(
                address.get() + written,
            )));
        }

        Ok(())
    }

    pub async fn write_memory(&self, address: VirtualAddress, bytes: &[u8]) -> Result<u64> {
        let stop = self.stopped_selection().await?.stop;
        self.write_memory_at(stop, address, bytes).await
    }

    pub async fn write_memory_at(
        &self,
        stop: StopId,
        address: VirtualAddress,
        bytes: &[u8],
    ) -> Result<u64> {
        let selection = self.stopped_selection().await?;

        self.request(|reply| {
            Request::Control(protocol::ControlRequest::WriteMemory {
                process_id: selection.process,
                stop_id: stop,
                address,
                bytes: bytes.into(),
                reply,
            })
        })
        .await
    }

    pub async fn runtime_address(&self, name: &str) -> Result<VirtualAddress> {
        let loaded = self.loaded_module().await?;
        let mut modules = vec![(loaded, self.module_image())];

        for record in self.loaded_modules().await?.modules.iter() {
            if record.module.id != loaded.id
                && let Ok(image) = self.loaded_module_image(record.module.id).await
            {
                modules.push((record.module, image));
            }
        }

        let mut found = BTreeSet::new();

        for (module, image) in &modules {
            let symbols = image.symbols_answering(name).collect::<Vec<_>>();

            if let Some(exported) = symbols
                .iter()
                .filter(|symbol| symbol.exported())
                .min_by_key(|symbol| (symbol.name() != name, !symbol.name().contains("@@")))
            {
                return module.virtual_address(exported.address());
            }

            for symbol in symbols {
                found.insert(module.virtual_address(symbol.address())?);
            }
        }

        let mut found = found.into_iter();

        match (found.next(), found.next()) {
            (Some(address), None) => Ok(address),
            (None, _) => Err(Error::SymbolNotFound(name.to_owned())),
            (Some(_), Some(_)) => Err(Error::DuplicateSymbol(name.to_owned())),
        }
    }

    pub async fn describe_address(&self, address: VirtualAddress) -> Result<AddressDescription> {
        let selection = self.stopped_selection().await?;

        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::DescribeAddress {
                stop_id: selection.stop,
                address,
                reply,
            })
        })
        .await
    }

    pub async fn disassemble(&self, query: DisassemblyQuery) -> Result<Disassembly> {
        self.selected().await?.disassemble(query).await
    }

    pub async fn current_location(&self) -> Result<ExecutionLocation> {
        self.selected().await?.location().await
    }

    pub async fn source_context(&self, radius: u32) -> Result<SourceContext> {
        self.selected().await?.source_context(radius).await
    }

    pub(crate) async fn source_context_at(
        &self,
        module: ModuleId,
        location: Option<SourceLocation>,
        radius: u32,
    ) -> Result<SourceContext> {
        let location = location.ok_or(Error::SourceLocationUnavailable)?;

        let file = self
            .loaded_module_image(module)
            .await?
            .source_file(location.file)
            .cloned()
            .ok_or(Error::SourceLocationUnavailable)?;

        self.source_around(file.path, location.line, location.column, radius)
            .await
    }

    pub(crate) async fn source_around(
        &self,
        recorded: Arc<PathBuf>,
        line: LineNumber,
        column: Option<ColumnNumber>,
        radius: u32,
    ) -> Result<SourceContext> {
        let (path, contents) = self.read_source(&recorded).await?;

        let all_lines: Vec<_> = contents.lines().collect();
        let number = line;
        let line = number.get();
        let target = usize::try_from(line)
            .ok()
            .and_then(|line| line.checked_sub(1))
            .filter(|line| *line < all_lines.len())
            .ok_or_else(|| Error::SourceLineOutOfRange {
                path: path.clone(),
                line,
            })?;

        let radius = radius as usize;
        let start = target.saturating_sub(radius);
        let end = target
            .saturating_add(radius)
            .saturating_add(1)
            .min(all_lines.len());

        let lines = all_lines
            .get(start..end)
            .ok_or_else(|| Error::internal("the source window lies within the file"))?
            .iter()
            .enumerate()
            .map(|(offset, text)| {
                Some(SourceLine {
                    number: LineNumber::new((start + offset + 1) as u64)?,
                    text: Arc::from(*text),
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Error::internal("source line numbers are nonzero"))?
            .into();

        Ok(SourceContext {
            recorded,
            path: Arc::new(path),
            line: number,
            column,
            lines,
        })
    }

    pub async fn read_source_file(&self, file: &SourceFile) -> Result<(PathBuf, String)> {
        self.read_source(&file.path).await
    }

    pub async fn read_recorded_source(&self, recorded: &Path) -> Result<(PathBuf, String)> {
        self.read_source(recorded).await
    }

    async fn read_source(&self, recorded: &Path) -> Result<(PathBuf, String)> {
        let candidates = self.source_paths.candidates(recorded);

        for candidate in &candidates {
            match tokio::fs::read_to_string(candidate).await {
                Ok(contents) => return Ok((candidate.clone(), contents)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Error::SourceFileRead {
                        path: candidate.clone(),
                        error,
                    });
                }
            }
        }

        Err(Error::SourceFileMissing {
            path: recorded.to_owned(),
            tried: candidates,
        })
    }

    pub async fn snapshot(&self) -> Result<StateSnapshot> {
        self.request(|reply| Request::Snapshot { reply }).await
    }

    pub async fn tasks(&self, from: Option<TaskCursor>, limit: usize) -> Result<TaskPage> {
        self.task_page(from, limit, false).await
    }

    pub async fn program_tasks(&self, from: Option<TaskCursor>, limit: usize) -> Result<TaskPage> {
        self.task_page(from, limit, true).await
    }

    pub async fn program_tasks_at(
        &self,
        stop: StopId,
        from: Option<TaskCursor>,
        limit: usize,
    ) -> Result<TaskPage> {
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::Tasks {
                stop_id: stop,
                from,
                limit,
                program_only: true,
                reply,
            })
        })
        .await
    }

    async fn task_page(
        &self,
        from: Option<TaskCursor>,
        limit: usize,
        program_only: bool,
    ) -> Result<TaskPage> {
        let selection = self.stopped_selection().await?;
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::Tasks {
                stop_id: selection.stop,
                from,
                limit,
                program_only,
                reply,
            })
        })
        .await
    }

    pub async fn backtrace(&self) -> Result<Backtrace> {
        self.selected().await?.backtrace().await
    }

    pub async fn registers(&self) -> Result<RegisterSnapshot> {
        self.selected().await?.registers().await
    }

    pub async fn variables(&self) -> Result<VariableSnapshot> {
        self.variables_with_limits(InspectionLimits::default())
            .await
    }

    pub async fn variables_with_limits(
        &self,
        limits: InspectionLimits,
    ) -> Result<VariableSnapshot> {
        self.selected().await?.variables_with_limits(limits).await
    }

    pub async fn variable(&self, name: impl Into<String>) -> Result<Variable> {
        let name = name.into();
        let snapshot = self
            .selected()
            .await?
            .variable_query(
                VariableQuery::Name(name.clone()),
                InspectionLimits::default(),
            )
            .await?;

        snapshot
            .variables
            .first()
            .cloned()
            .ok_or(Error::VariableNotFound(name))
    }

    pub async fn evaluate(&self, expression: &Expression) -> Result<Evaluation> {
        self.selected().await?.evaluate(expression).await
    }

    pub async fn evaluate_call(&self, expression: &str) -> Result<crate::RuntimeEvalResult> {
        self.selected().await?.evaluate_call(expression).await
    }

    pub async fn evaluate_with(
        &self,
        expression: &Expression,
        mode: EvaluationMode,
        limits: InspectionLimits,
    ) -> Result<Evaluation> {
        self.selected()
            .await?
            .evaluate_with(expression, mode, limits)
            .await
    }

    pub async fn expression_type(&self, expression: &Expression) -> Result<TypeInfo> {
        self.selected().await?.expression_type(expression).await
    }

    pub async fn explain_view(&self, expression: &Expression) -> Result<ViewExplanation> {
        self.selected().await?.explain_view(expression).await
    }

    pub async fn record_kernels(&self, expression: &Expression) -> Result<Vec<String>> {
        self.selected().await?.record_kernels(expression).await
    }

    pub async fn load_views(
        &self,
        files: &[(&str, &str)],
        kernels: &[view_files::KernelFile],
        renderers: &[view_files::RendererFile],
    ) -> Result<Arc<[ViewFileError]>> {
        let mut views = view::ViewSet::new(files.iter().copied());
        for renderer in renderers {
            views.add_renderers(
                &renderer.path,
                [(renderer.name.as_str(), renderer.module.as_slice())],
            );
        }

        for kernel in kernels {
            views.add_kernels(
                &kernel.path,
                [(
                    kernel.name.as_str(),
                    kernel.path.as_str(),
                    kernel.module.as_slice(),
                )],
            );
        }

        let views = Arc::new(views);
        let errors: Arc<[ViewFileError]> = views.errors().into();

        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SetViews { views, reply })
        })
        .await?;

        Ok(errors)
    }

    pub async fn explain_type(&self, name: &str) -> Result<Vec<TypeViews>> {
        let name = name.to_owned();
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::ExplainType { name, reply })
        })
        .await
    }

    pub async fn check_views(&self) -> Result<ViewCheck> {
        self.request(|reply| Request::Inspect(protocol::InspectRequest::CheckViews { reply }))
            .await
    }

    pub async fn enable_views(&self, enabled: bool) -> Result<()> {
        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::EnableViews { enabled, reply })
        })
        .await
    }

    pub async fn release_on_shutdown(&self) -> Result<()> {
        self.request(|reply| {
            Request::Control(protocol::ControlRequest::ReleaseOnShutdown { reply })
        })
        .await
    }

    /// Returns what it was before.
    pub async fn set_step_runtime(
        &self,
        runtime: crate::StepRuntime,
    ) -> Result<crate::StepRuntime> {
        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SetStepRuntime { runtime, reply })
        })
        .await
    }

    pub async fn set_step_skips(&self, skips: StepSkips) -> Result<()> {
        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SetStepSkips { skips, reply })
        })
        .await
    }

    pub async fn inspect(&self, expression: &Expression) -> Result<InspectedValue> {
        self.inspect_with_limits(expression, InspectionLimits::default())
            .await
    }

    pub async fn inspect_with_limits(
        &self,
        expression: &Expression,
        limits: InspectionLimits,
    ) -> Result<InspectedValue> {
        self.selected()
            .await?
            .inspect_with_limits(expression, limits)
            .await
    }

    pub async fn main_global(&self, id: GlobalVariableId) -> Result<Variable> {
        let module = self.loaded_module().await?;

        self.loaded_global(GlobalVariableReference {
            module: module.id,
            image: module.image,
            variable: id,
        })
        .await
    }

    pub async fn loaded_global(&self, global: GlobalVariableReference) -> Result<Variable> {
        self.selected()
            .await?
            .global_with_limits(global, InspectionLimits::default())
            .await
    }

    pub async fn dereference(
        &self,
        reference: Box<DereferenceReference>,
    ) -> Result<DereferencedValue> {
        self.dereference_with_limits(reference, InspectionLimits::default())
            .await
    }

    pub async fn dereference_with_limits(
        &self,
        reference: Box<DereferenceReference>,
        limits: InspectionLimits,
    ) -> Result<DereferencedValue> {
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::Dereference {
                reference,
                limits,
                reply,
            })
        })
        .await
    }

    pub async fn value_children(
        &self,
        reference: Arc<ValueChildrenReference>,
        query: ValueChildQuery,
    ) -> Result<ValueChildPage> {
        self.value_children_with_limits(reference, query, InspectionLimits::default())
            .await
    }

    pub async fn value_children_with_limits(
        &self,
        reference: Arc<ValueChildrenReference>,
        query: ValueChildQuery,
        limits: InspectionLimits,
    ) -> Result<ValueChildPage> {
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::ValueChildren {
                reference,
                query,
                limits,
                reply,
            })
        })
        .await
    }

    pub async fn visualizer_inputs(
        &self,
        reference: Arc<VisualizerReference>,
        limits: InspectionLimits,
    ) -> Result<VisualizerInputs> {
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::VisualizerInputs {
                reference,
                limits,
                reply,
            })
        })
        .await
    }

    pub async fn numbers(
        &self,
        reference: Arc<ValueChildrenReference>,
        most_bytes: u64,
    ) -> Result<Option<Numbers>> {
        self.numbers_range(reference, 0, None, most_bytes).await
    }

    pub async fn numbers_range(
        &self,
        reference: Arc<ValueChildrenReference>,
        start: u64,
        count: Option<u64>,
        most_bytes: u64,
    ) -> Result<Option<Numbers>> {
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::Numbers {
                reference,
                start,
                count,
                most_bytes,
                reply,
            })
        })
        .await
    }

    pub async fn renderers(&self) -> Result<Arc<[Arc<Renderer>]>> {
        self.request(|reply| Request::Inspect(protocol::InspectRequest::Renderers { reply }))
            .await
    }

    pub async fn globals(&self, query: GlobalVariableQuery) -> Result<GlobalVariablePage> {
        self.request(|reply| Request::Inspect(protocol::InspectRequest::Globals { query, reply }))
            .await
    }

    pub async fn loaded_modules(&self) -> Result<LoadedModuleSnapshot> {
        self.request(|reply| Request::Inspect(protocol::InspectRequest::LoadedModules { reply }))
            .await
    }

    pub async fn loaded_scripts(&self) -> Result<Arc<[Arc<str>]>> {
        self.request(|reply| Request::Inspect(protocol::InspectRequest::LoadedScripts { reply }))
            .await
    }

    pub async fn loaded_module_image(&self, module: ModuleId) -> Result<Arc<ModuleImage>> {
        self.request(|reply| {
            Request::Inspect(protocol::InspectRequest::ModuleImage { module, reply })
        })
        .await
    }

    pub async fn select_frame(&self, frame: StackFrameId) -> Result<StackFrame> {
        let selection = self.stopped_selection().await?;

        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SelectFrame {
                stop_id: selection.stop,
                context: selection.execution,
                frame,
                reply,
            })
        })
        .await
    }

    pub async fn select_context(&self, context: impl Into<ExecutionContext>) -> Result<()> {
        let selection = self.stopped_selection().await?;
        let context = context.into();

        self.request(|reply| {
            Request::SessionConfig(protocol::ConfigRequest::SelectContext {
                stop_id: selection.stop,
                context,
                reply,
            })
        })
        .await
    }

    async fn loaded_module(&self) -> Result<LoadedModule> {
        self.request(|reply| Request::Inspect(protocol::InspectRequest::LoadedModule { reply }))
            .await
    }

    async fn selected(&self) -> Result<StopView<'_>> {
        let selection = self.stopped_selection().await?;
        Ok(self.at(StopContext {
            stop: selection.stop,
            execution: selection.execution,
            frame: selection.frame,
        }))
    }

    #[must_use]
    pub const fn at(&self, context: StopContext) -> StopView<'_> {
        StopView {
            handle: self,
            context,
        }
    }

    async fn stopped_selection(&self) -> Result<StoppedSelection> {
        self.request(|reply| Request::Inspect(protocol::InspectRequest::StoppedSelection { reply }))
            .await
    }

    pub(crate) async fn ended(&self) {
        self.requests.closed().await;
    }

    #[doc(hidden)]
    #[must_use]
    pub fn has_ended(&self) -> bool {
        self.requests.is_closed()
    }

    async fn wait_for_execution(
        &self,
        events: &mut broadcast::Receiver<DebuggerEvent>,
        execution: ExecutionId,
    ) -> Result<StopReason> {
        loop {
            let event = tokio::select! {
                biased;
                event = events.recv() => event,
                () = self.requests.closed() => return Err(Error::RequestCancelled),
            };

            let lagged = match event {
                Ok(event) => match execution_end(event, execution) {
                    Some(end) => return end,
                    None => continue,
                },
                Err(broadcast::error::RecvError::Closed) => return Err(Error::RequestCancelled),
                Err(broadcast::error::RecvError::Lagged(count)) => count,
            };

            if let InferiorState::Running {
                execution_id: Some(running),
                ..
            } = self.snapshot().await?.inferior
                && running == execution
            {
                continue;
            }

            loop {
                match events.try_recv() {
                    Ok(event) => {
                        if let Some(end) = execution_end(event, execution) {
                            return end;
                        }
                    }
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(broadcast::error::TryRecvError::Closed) => {
                        return Err(Error::RequestCancelled);
                    }
                    Err(broadcast::error::TryRecvError::Empty) => {
                        return Err(Error::EventStreamLagged(lagged));
                    }
                }
            }
        }
    }

    pub(crate) async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        let (send, receive) = oneshot::channel();

        self.requests
            .send(ControllerMessage::Request(make(send)))
            .await
            .map_err(|_| Error::RequestQueueClosed)?;

        receive.await.map_err(|_| Error::ReplyDropped)?
    }
}
