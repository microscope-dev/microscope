use super::*;

#[derive(Debug, Default)]
pub struct ScriptedRuntime {
    pub(crate) agent: Option<Arc<dyn crate::runtime_model::RuntimeAgent>>,
    pub(super) internal: Vec<crate::runtime_model::HookPlace>,
    pub(super) events: std::sync::Mutex<
        std::collections::VecDeque<std::result::Result<crate::runtime_model::HookEvent, Arc<str>>>,
    >,
    pub(super) inspector_hook: Option<ImageAddress>,
    pub(crate) inspector_endpoint: std::sync::Mutex<Option<ScriptedEndpoint>>,
}

type ScriptedEndpoint = std::result::Result<(std::net::SocketAddr, Arc<str>), Arc<str>>;

impl ScriptedRuntime {
    pub(crate) fn inspected(hook: ImageAddress) -> Self {
        Self {
            inspector_hook: Some(hook),
            ..Self::default()
        }
    }

    pub(super) fn reports(
        &self,
        event: std::result::Result<crate::runtime_model::HookEvent, Arc<str>>,
    ) {
        self.events.lock().expect("the script").push_back(event);
    }
}

impl crate::runtime_model::RuntimeModel for ScriptedRuntime {
    fn agent(&self) -> Option<&dyn crate::runtime_model::RuntimeAgent> {
        self.agent.is_some().then_some(self)
    }

    fn interpreted_runtime(&self) -> Option<&dyn crate::runtime_model::InterpretedRuntime> {
        Some(self)
    }

    fn native_inspector(&self) -> Option<&dyn crate::runtime_model::NativeInspectorRuntime> {
        self.inspector_hook.is_some().then_some(self)
    }
}

impl crate::runtime_model::RuntimeAgent for ScriptedRuntime {
    fn library(&self) -> Vec<u8> {
        self.agent.as_deref().expect("scripted agent").library()
    }

    fn control_symbol(&self) -> &'static str {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .control_symbol()
    }

    fn entries(&self) -> &[ImageAddress] {
        self.agent.as_deref().expect("scripted agent").entries()
    }

    fn eligible_thread(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        preferred: Option<crate::ThreadId>,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<crate::ThreadId, crate::runtime_model::AgentFailure> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .eligible_thread(stop, preferred, arming)
    }

    fn script(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        library: &str,
        generation: u64,
        process: crate::runtime_model::TargetProcessId,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<String, Arc<str>> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .script(stop, library, generation, process, arming)
    }

    fn inject(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        script: &str,
        thread: crate::ThreadId,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<
        crate::runtime_model::PreparedAgentRequest,
        crate::runtime_model::AgentFailure,
    > {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .inject(stop, script, thread, arming)
    }

    fn command(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        control: VirtualAddress,
        previous: u64,
        generation: u64,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<Vec<crate::runtime_model::RuntimeWrite>, Arc<str>> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .command(stop, control, previous, generation, arming)
    }

    fn process_scope_required(&self) -> bool {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .process_scope_required()
    }

    fn assignments_refused(&self) -> Option<&'static str> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .assignments_refused()
    }

    fn wanted(&self, arming: &crate::runtime_model::Arming<'_>) -> bool {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .wanted(arming)
    }

    fn internal_hooks(&self) -> &[crate::runtime_model::HookPlace] {
        &self.internal
    }

    fn hook_event(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _hook: crate::runtime_model::HookPlace,
        _registers: &RegisterFile,
    ) -> std::result::Result<crate::runtime_model::HookEvent, Arc<str>> {
        self.events
            .lock()
            .expect("the script")
            .pop_front()
            .unwrap_or_else(|| Err("the script reports no more hits".into()))
    }
}

impl crate::runtime_model::NativeInspectorRuntime for ScriptedRuntime {
    fn inspector_hook(&self) -> Option<ImageAddress> {
        self.inspector_hook
    }

    fn inspector_target(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _caller: VirtualAddress,
        _delegate: VirtualAddress,
    ) -> std::result::Result<Option<Arc<str>>, Arc<str>> {
        Ok(self.inspector_hook.map(|_| Arc::from("0f2b5c1e-uuid")))
    }

    fn inspector_endpoint(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
    ) -> std::result::Result<Option<(std::net::SocketAddr, Arc<str>)>, Arc<str>> {
        self.inspector_endpoint
            .lock()
            .expect("the script")
            .clone()
            .transpose()
    }

    fn inspector_agent(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
    ) -> std::result::Result<Option<(VirtualAddress, Arc<str>)>, Arc<str>> {
        Ok(self
            .inspector_hook
            .map(|_| (VirtualAddress::new(0x7000), Arc::from("0f2b5c1e-uuid"))))
    }

    fn inspector_message_received(&self) -> Option<ImageAddress> {
        self.inspector_hook.map(|_| ImageAddress::new(0x60))
    }

    fn inspector_received_matches(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _message: VirtualAddress,
        _expected: &[u8],
    ) -> std::result::Result<bool, Arc<str>> {
        Ok(true)
    }
}

impl crate::runtime_model::InterpretedRuntime for ScriptedRuntime {
    fn interpreted_language(&self) -> crate::SourceLanguage {
        crate::SourceLanguage::Python
    }

    fn resolve_breakpoint(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        spec: &BreakpointSpec,
    ) -> Option<std::result::Result<Vec<crate::ManagedPlace>, Arc<str>>> {
        let (path, line) = match spec {
            BreakpointSpec::Source { path, line } => (path, line),
            BreakpointSpec::Function(name) => {
                let name = name.strip_prefix("js:")?.into();
                return Some(Ok(vec![crate::ManagedPlace::Function { name }]));
            }
            _ => return None,
        };

        let name = path.to_str()?;

        if name == "refused.scripted" {
            return Some(Err("the script refuses the file".into()));
        }

        name.ends_with(".scripted").then(|| {
            Ok(vec![crate::ManagedPlace::Line {
                path: name.into(),
                line: u32::try_from(line.get()).expect("a small line"),
            }])
        })
    }

    fn interpreted_locals(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<Vec<crate::runtime_model::InterpretedLocal>, Arc<str>> {
        Err("the script interprets no frames".into())
    }

    fn interpreted_children(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _target: (crate::runtime_model::InterpretedHandle, &[u64]),
        _range: std::ops::Range<u64>,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<Vec<crate::runtime_model::InterpretedChild>, Arc<str>> {
        Err("the script interprets no objects".into())
    }

    fn interpreted_name(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _name: &str,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        Option<crate::runtime_model::InterpretedName>,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_variable(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _slot: u32,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedHandle,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_watch(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _slot: u32,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedWatch,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_frame_runs(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _thread: crate::ThreadId,
        _frame: VirtualAddress,
        _code: VirtualAddress,
        _watched: VirtualAddress,
    ) -> std::result::Result<bool, Arc<str>> {
        Err("the script interprets no frames".into())
    }

    fn interpreted_watched(
        &self,
        _bits: u64,
    ) -> std::result::Result<Option<crate::runtime_model::InterpretedHandle>, Arc<str>> {
        Err("the script interprets no frames".into())
    }

    fn interpreted_step(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _taken: crate::runtime_model::InterpretedStep<'_>,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedHandle,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_operand(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedOperand,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_length(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<u64, crate::runtime_model::InterpretedFailure> {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn object_types(&self) -> Option<crate::runtime_model::ObjectTypes> {
        None
    }

    fn interpreted_address(
        &self,
        _handle: crate::runtime_model::InterpretedHandle,
    ) -> Option<VirtualAddress> {
        None
    }

    fn interpreted_handle(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _address: VirtualAddress,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedHandle,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_lineage(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _class: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        Vec<microscope_core::TypeIdentity>,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_value(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> crate::runtime_model::InterpretedSlot {
        crate::runtime_model::InterpretedSlot::Unreadable("the script interprets no objects".into())
    }
}

pub struct FlatUnwindInfo;

impl UnwindInfo for FlatUnwindInfo {
    fn cfa(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        Ok(VirtualAddress::new(0x1000))
    }

    fn unwind(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        Err(UnwindTermination::Complete)
    }
}

pub fn scripted_runtime(harness: &WatchHarness, runtime: ScriptedRuntime) -> Arc<ScriptedRuntime> {
    let runtime = Arc::new(runtime);
    let image = Arc::clone(&harness.controller.modules.main.image);
    harness
        .controller
        .runtimes
        .models
        .borrow_mut()
        .insert(image.id(), vec![Ok(Arc::clone(&runtime) as _)]);
    runtime
}
