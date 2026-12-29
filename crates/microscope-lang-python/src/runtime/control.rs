//! Execution control for `CPython`: agent injection, command-slot updates, and request retirement.
//!
//! `CPython` 3.14+ injects requests directly into an eligible thread via PEP 768; 3.12 and 3.13
//! rely on a pre-bootstrapped agent thread. Once loaded, configuration updates are written into
//! the hook library's shared control page instead of re-injecting scripts.

use std::sync::Arc;

use super::{PythonRuntime, agent, exceptions, frames, injection, objects, threads, values};
use crate::layout::{Field, PythonLayout};
use microscope_core::{ImageAddress, ThreadId, VirtualAddress};
use microscope_runtimes::runtime_model::{
    AgentFailure, AgentRequestTicket, AgentRetirement, AgentRetirementProof, Arming, AssignedValue,
    PreparedAgentRequest, RuntimeAgent, RuntimeStop, RuntimeWrite, TargetProcessId,
};

impl PythonRuntime {
    fn prepare_agent(
        &self,
        stop: &dyn RuntimeStop,
        script: &str,
        (preferred, only): (Option<ThreadId>, Option<ThreadId>),
        arming: &Arming<'_>,
    ) -> Result<injection::Plan, AgentFailure> {
        let reading = self.reading()?;
        let returning = arming
            .step
            .filter(|step| step.returning)
            .map(|step| step.thread);
        let preferred = returning.or(preferred);
        let mut evidence = Vec::new();
        let identities = threads::ThreadIds::read(stop.threads(), |catalog| {
            evidence = stop.target_thread_ids(catalog);
            evidence.clone()
        })?;
        let bias = stop.load_bias();
        let mut candidates = evidence
            .into_iter()
            .filter_map(|(thread, native)| {
                if identities.lookup(native.get()) != Ok(thread)
                    || only.is_some_and(|only| only != thread)
                {
                    return None;
                }
                if returning == Some(thread) {
                    return Some(injection::Candidate { thread, native });
                }
                // Requesting any live CPython thread (not just threads currently
                // inside _PyEval_EvalFrameDefault) ensures attaching hits
                // breakpoints even when threads are sleeping in C/syscalls.
                let _ = (bias, &self.entries, &self.evaluation);
                Some(injection::Candidate { thread, native })
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable_by_key(|candidate| {
            (Some(candidate.thread) != preferred, candidate.thread)
        });
        candidates.dedup();

        let mut budget = microscope_core::inspection::InspectionBudget::new(
            microscope_core::InspectionLimits::default(),
        );
        let mut classification = None;
        let result = reading.values(stop, &mut budget, |values, code| {
            let plan = injection::prepare(&values.reader, values.runtime, script, &candidates)
                .map_err(|failure| {
                    let reason: Arc<str> = failure.to_string().into();
                    classification = Some(failure);
                    reason
                })?;
            debug_assert!(
                only.is_none_or(|only| plan.thread == only),
                "the request is planned on thread {}, not on thread {only:?} it must run on",
                plan.thread
            );

            let mut walk = frames::Walk {
                reader: values.reader,
                code,
                code_type: values.types.code,
            };
            let (frames, gap) = walk.thread(&plan.state);
            if let Some(gap) = gap {
                return Err(gap);
            }

            for frame in frames {
                let globals = VirtualAddress::new(
                    values.reader.field_word(frame.frame, Field::FrameGlobals)?,
                );
                let values::Object::Dict(dict) = values.object(globals)? else {
                    return Err("the injection frame's globals are not a dictionary".into());
                };
                let name = values
                    .lookup(
                        dict,
                        &microscope_runtimes::runtime_model::InterpretedKey::Text(
                            b"__name__".to_vec(),
                        ),
                    )
                    .map_err(|failure| match failure {
                        microscope_runtimes::runtime_model::InterpretedFailure::Refused(
                            _,
                            reason,
                        ) => reason,
                        microscope_runtimes::runtime_model::InterpretedFailure::Unavailable(
                            reason,
                        ) => reason.to_string().into(),
                    })?;

                if let Some(name) = name
                    && &*values.reader.string(name)? == "_microscope_agent"
                {
                    classification = Some(AgentFailure::NoThread);
                    return Err("a previous agent call is still executing".into());
                }
            }

            Ok(plan)
        });
        result.map_err(|reason| classification.unwrap_or(AgentFailure::Unavailable(reason)))
    }
}

fn probes<'a>(arming: &Arming<'a>) -> Result<Vec<agent::Probe<'a>>, Arc<str>> {
    arming
        .breakpoints
        .iter()
        .map(|arm| {
            let number = arm
                .number
                .checked_add(1)
                .ok_or_else(|| Arc::<str>::from("Python breakpoint identifiers are exhausted"))?;
            let condition = arm.condition.as_deref();
            let hit_condition = arm.hit_condition.map(|hc| {
                let op = match hc.comparison {
                    microscope_runtimes::runtime_model::ManagedHitComparison::Equal => "==",
                    microscope_runtimes::runtime_model::ManagedHitComparison::NotEqual => "!=",
                    microscope_runtimes::runtime_model::ManagedHitComparison::Less => "<",
                    microscope_runtimes::runtime_model::ManagedHitComparison::LessOrEqual => "<=",
                    microscope_runtimes::runtime_model::ManagedHitComparison::Greater => ">",
                    microscope_runtimes::runtime_model::ManagedHitComparison::GreaterOrEqual => {
                        ">="
                    }
                    microscope_runtimes::runtime_model::ManagedHitComparison::Multiple => "%",
                };
                (op, hc.target)
            });
            let log_message = arm.log_message.as_deref();
            let hit_count = arm.hit_count;
            match &arm.place {
                microscope_core::ManagedPlace::Line { path, line } => Ok((
                    "LINE",
                    1,
                    number,
                    path.as_ref(),
                    *line,
                    "",
                    condition,
                    hit_condition,
                    log_message,
                    hit_count,
                )),
                microscope_core::ManagedPlace::Function { name } => Ok((
                    "PY_START",
                    1,
                    number,
                    "",
                    0,
                    name.as_ref(),
                    condition,
                    hit_condition,
                    log_message,
                    hit_count,
                )),
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StepOrigin {
    native: u64,
    depth: u32,
    code: VirtualAddress,
    name: Option<Arc<str>>,
}

impl super::Reading {
    fn step_origin(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: VirtualAddress,
        slot: Option<u32>,
    ) -> Result<StepOrigin, Arc<str>> {
        let code_type = stop
            .load_bias()
            .load(self.code_type)
            .ok_or_else(|| Arc::<str>::from("CPython's code type lies outside the process"))?;
        self.read_values(stop, None, |values, table| {
            let (states, gaps) = threads::thread_states(&values.reader, values.runtime)?;
            let identities = threads::ThreadIds::new(stop)?;
            let state = states
                .iter()
                .filter(|state| state.frame.is_some())
                .find(|state| identities.resolve(state.native) == Ok(thread))
                .ok_or_else(|| -> Arc<str> {
                    gaps.first().map_or_else(
                        || "the stepping thread runs no Python".into(),
                        |gap| format!("the stepping thread's state cannot be read: {gap}").into(),
                    )
                })?;
            let mut walk = frames::Walk {
                reader: values.reader,
                code: table,
                code_type,
            };
            let (frames, end) = walk.thread(state);
            if let Some(end) = end {
                return Err(
                    format!("the stepping thread's frames cannot all be read: {end}").into(),
                );
            }

            let index = frames
                .iter()
                .position(|candidate| candidate.frame == frame)
                .ok_or("the stepping frame is not on its thread's stack")?;
            let depth = u32::try_from(frames.len() - 1 - index)
                .map_err(|_| "the stepping frame has too many callers")?;
            let record = values.reader.record(frame, Field::FrameSize)?;
            let (code, id) = walk.code_of(&record)?;
            let name = slot
                .map(|slot| {
                    let local = usize::try_from(slot)
                        .ok()
                        .and_then(|slot| table.locals(id).get(slot))
                        .ok_or("the variable is not the frame's")?;
                    Ok::<_, Arc<str>>(Arc::clone(table.name(local.name)))
                })
                .transpose()?;

            Ok(StepOrigin {
                native: state.native,
                depth,
                code,
                name,
            })
        })
    }

    fn assignment(
        &self,
        stop: &dyn RuntimeStop,
        arming: &Arming<'_>,
    ) -> Result<Option<agent::Assignment>, Arc<str>> {
        let Some(asked) = arming.assignment else {
            return Ok(None);
        };
        let number = asked
            .number
            .checked_add(1)
            .ok_or_else(|| Arc::<str>::from("Python assignment identifiers are exhausted"))?;
        let origin = self.step_origin(stop, asked.thread, asked.frame, Some(asked.slot))?;
        let name = origin
            .name
            .ok_or_else(|| Arc::<str>::from("the variable is not the frame's"))?;
        let value = match &asked.value {
            AssignedValue::Integer(decimal) => serde_json::json!(["int", decimal.as_ref()]),
            AssignedValue::Float(bits) => serde_json::json!(["float", bits]),
            AssignedValue::Bool(value) => serde_json::json!(["bool", u8::from(*value)]),
            AssignedValue::Text(text) => serde_json::json!(["str", text.as_ref()]),
            AssignedValue::Nothing => serde_json::json!(["none"]),
            AssignedValue::Object(object) => serde_json::json!(["object", object.get()]),
        };

        Ok(Some((
            number,
            origin.native,
            origin.depth,
            origin.code.get(),
            name.to_string(),
            value,
        )))
    }

    fn eval_request(
        &self,
        stop: &dyn RuntimeStop,
        arming: &Arming<'_>,
    ) -> Result<Option<agent::Eval>, Arc<str>> {
        let Some(asked) = arming.eval else {
            return Ok(None);
        };
        let number = asked
            .number
            .checked_add(1)
            .ok_or_else(|| Arc::<str>::from("Python evaluation identifiers are exhausted"))?;
        let origin = self.step_origin(stop, asked.thread, asked.frame, None)?;
        Ok(Some((
            number,
            origin.native,
            origin.depth,
            origin.code.get(),
            asked.expression.to_string(),
        )))
    }

    pub(super) fn native_callee(
        &self,
        stop: &dyn RuntimeStop,
        callable: VirtualAddress,
    ) -> Result<Option<VirtualAddress>, Arc<str>> {
        self.read_values(stop, None, |values, _| {
            let reader = &values.reader;
            let ty = VirtualAddress::new(reader.field_word(callable, Field::ObjectType)?);
            let definition = if ty == values.types.builtin {
                reader.field_word(callable, Field::BuiltinMethod)?
            } else if ty == values.types.method {
                reader.field_word(callable, Field::MethodDescrMethod)?
            } else {
                return Ok(None);
            };
            if definition == 0 {
                return Err(objects::malformed(callable, "built-in function"));
            }
            let function =
                reader.field_word(VirtualAddress::new(definition), Field::MethodDefMeth)?;

            Ok((function != 0).then_some(VirtualAddress::new(function)))
        })
    }

    fn step(
        &self,
        stop: &dyn RuntimeStop,
        arming: &Arming<'_>,
    ) -> Result<Option<agent::Step>, Arc<str>> {
        let Some(active) = arming.step else {
            return Ok(None);
        };
        let kind = match active.kind {
            _ if active.returning => agent::BACK,
            microscope_core::StepKind::IntoSource if active.from_native => agent::NATIVE_INTO,
            microscope_core::StepKind::OverSource if active.from_native => agent::NATIVE_OVER,
            microscope_core::StepKind::Out if active.from_native => agent::NATIVE_OUT,
            microscope_core::StepKind::IntoSource => agent::INTO,
            microscope_core::StepKind::OverSource => agent::OVER,
            microscope_core::StepKind::Out => agent::OUT,
            _ => return Err("Python code steps by lines: into, over, or out".into()),
        };
        let number = active
            .number
            .checked_add(1)
            .ok_or_else(|| Arc::<str>::from("Python step identifiers are exhausted"))?;
        let frame = active
            .frame
            .ok_or_else(|| Arc::<str>::from("Python steps begin in a frame its agent stopped"))?;
        let origin = self.step_origin(stop, active.thread, frame, None)?;

        Ok(Some((
            number,
            kind,
            origin.native,
            origin.depth,
            origin.code.get(),
            u8::from(active.library),
        )))
    }
}

const UNLISTED_CODE: &str = "CPython 3.13's free-threaded build stops listing code to its \
     collector once a second thread starts, so the agent could not find code already running; \
     Python breakpoints need 3.14t or a build with the GIL";

const UNSUPPORTED_HOOK_TARGET: &str = "microscope has no companion hook library for this Python target architecture and binary format";

impl PythonRuntime {
    const fn bootstrapped(&self) -> bool {
        self.version.minor() < 14
    }

    const fn agent_refused(&self) -> Option<&'static str> {
        if !super::hook_abi::is_supported(self.target) {
            Some(UNSUPPORTED_HOOK_TARGET)
        } else if self.free_threaded && self.version.minor() < 14 {
            Some(UNLISTED_CODE)
        } else {
            None
        }
    }
}

impl RuntimeAgent for PythonRuntime {
    fn library(&self) -> Vec<u8> {
        super::hook_abi::library_for(self.target).unwrap_or_default()
    }

    fn control_symbol(&self) -> &'static str {
        super::hook_abi::CONTROL_SYMBOL
    }

    fn entries(&self) -> &[ImageAddress] {
        &self.entries
    }

    fn eligible_thread(
        &self,
        stop: &dyn RuntimeStop,
        preferred: Option<ThreadId>,
        arming: &Arming<'_>,
    ) -> Result<ThreadId, AgentFailure> {
        if let Some(reason) = self.agent_refused() {
            return Err(AgentFailure::Refused(reason.into()));
        }
        self.reading()?;
        if self.bootstrapped() {
            if arming.step.is_some_and(|step| step.returning) {
                return Err(AgentFailure::Refused(
                    "CPython 3.12 and 3.13 cannot run a step back's request on its own thread"
                        .into(),
                ));
            }
            let threads = stop.threads();
            return preferred
                .filter(|thread| threads.contains(thread))
                .or_else(|| threads.first().copied())
                .ok_or(AgentFailure::NoThread);
        }
        self.prepare_agent(stop, "/", (preferred, None), arming)
            .map(|plan| plan.thread)
    }

    fn script(
        &self,
        stop: &dyn RuntimeStop,
        library: &str,
        generation: u64,
        process: TargetProcessId,
        arming: &Arming<'_>,
    ) -> Result<String, Arc<str>> {
        let stepping = self.reading()?.step(stop, arming)?;
        let exceptions = exceptions::bits(&arming.exceptions);
        let source = agent::script_with_filter(
            library,
            generation,
            &probes(arming)?,
            stepping,
            exceptions,
            arming.exceptions.raised_filter(),
        )
        .map_err(|failure| Arc::<str>::from(failure.to_string()))?;
        let claim_key = serde_json::to_string(&format!("_microscope_asked_{library}_{generation}"))
            .map_err(|failure| Arc::<str>::from(failure.to_string()))?;
        let mut script = format!(
            "import os as __microscope_os, sys as __microscope_sys, _thread as __microscope_thread\n\
             if __microscope_os.getpid() == {} and __microscope_sys.__dict__.setdefault({claim_key}, __microscope_thread.get_ident()) == __microscope_thread.get_ident():\n\
             \x20\x20\x20\x20try:\n",
            process.get()
        );
        for line in source.lines() {
            script.push_str("        ");
            script.push_str(line);
            script.push('\n');
        }
        script.push_str("    except Exception:\n        pass\n");
        Ok(script)
    }

    fn inject(
        &self,
        stop: &dyn RuntimeStop,
        script: &str,
        thread: ThreadId,
        arming: &Arming<'_>,
    ) -> Result<PreparedAgentRequest, AgentFailure> {
        if self.bootstrapped() {
            return Ok(PreparedAgentRequest {
                writes: Vec::new(),
                ticket: Arc::new(microscope_runtimes::runtime_model::BootstrapTicket),
                bootstrapped: true,
            });
        }
        let primary = self.prepare_agent(stop, script, (Some(thread), Some(thread)), arming)?;
        let reading = self.reading()?;
        let runtime = stop
            .load_bias()
            .load(reading.runtime.start)
            .ok_or_else(|| AgentFailure::from("the runtime address overflows"))?;

        let mut plans = vec![primary];
        let returning = arming.step.is_some_and(|step| step.returning);
        if !returning {
            // Ask every other live CPython thread as well so an idle main
            // thread cannot starve a busy worker; `Ticket::retire` clears all
            // unread requests once the first thread acknowledges.
            for other in stop.threads() {
                if other == thread {
                    continue;
                }
                if let Ok(plan) =
                    self.prepare_agent(stop, script, (Some(other), Some(other)), arming)
                    && !plans
                        .iter()
                        .any(|existing| existing.state.address == plan.state.address)
                {
                    plans.push(plan);
                }
            }
        }
        let writes = plans
            .iter()
            .flat_map(|plan| plan.writes.iter().cloned())
            .collect();
        Ok(PreparedAgentRequest {
            ticket: tickets(&reading.layout, runtime, &plans),
            writes,
            bootstrapped: false,
        })
    }

    fn command(
        &self,
        stop: &dyn RuntimeStop,
        control: VirtualAddress,
        previous: u64,
        generation: u64,
        arming: &Arming<'_>,
    ) -> Result<Vec<RuntimeWrite>, Arc<str>> {
        let reading = self.reading()?;
        let stepping = reading.step(stop, arming)?;
        let assignment = reading.assignment(stop, arming)?;
        let eval = reading.eval_request(stop, arming)?;
        let exceptions = exceptions::bits(&arming.exceptions);
        command_with_eval(
            stop,
            control,
            (previous, generation),
            &probes(arming)?,
            stepping,
            (exceptions, arming.exceptions.raised_filter()),
            (assignment, eval),
        )
    }

    fn process_scope_required(&self) -> bool {
        self.free_threaded
    }

    fn reports_bindings(&self) -> bool {
        true
    }

    fn steps_from_native(&self) -> bool {
        true
    }

    fn assignments_refused(&self) -> Option<&'static str> {
        self.bootstrapped().then_some(
            "assignments need CPython 3.14 or later: 3.12 and 3.13 take the agent through a \
             thread of its own, which may hold what an assignment changes",
        )
    }

    fn wanted(&self, arming: &Arming<'_>) -> bool {
        !arming.breakpoints.is_empty()
            || arming.step.is_some()
            || arming.assignment.is_some()
            || arming.eval.is_some()
            || exceptions::bits(&arming.exceptions) != 0
    }

    fn internal_hooks(&self) -> &[microscope_runtimes::runtime_model::HookPlace] {
        &[microscope_runtimes::runtime_model::HookPlace::Companion(
            super::hook_abi::TRAP_SYMBOL,
        )]
    }

    fn hook_event(
        &self,
        stop: &dyn RuntimeStop,
        hook: microscope_runtimes::runtime_model::HookPlace,
        registers: &microscope_debuginfo::unwind::RegisterFile,
    ) -> Result<microscope_runtimes::runtime_model::HookEvent, Arc<str>> {
        use microscope_runtimes::runtime_model::{HookEvent, HookPlace};
        if matches!(hook, HookPlace::Own(address) if self.entries.contains(&address)) {
            return Ok(HookEvent::AgentEntry);
        }
        if hook != HookPlace::Companion(super::hook_abi::TRAP_SYMBOL) {
            return Err("not Python's agent hook".into());
        }
        let args = microscope_debuginfo::unwind::arguments(self.target.architecture);
        let [first, second, third, ..] = *args else {
            return Err("architecture has fewer than three C-ABI argument registers".into());
        };
        let argument = |register| {
            registers.get(register).ok_or_else(|| -> Arc<str> {
                format!("Python agent hook argument register {register} is unavailable").into()
            })
        };
        let report = agent::decode(argument(first)?, argument(second)?, argument(third)?)?;

        Ok(match report {
            agent::Report::Armed { generation } => HookEvent::Armed { generation },
            agent::Report::Failed {
                generation,
                failure,
            } => HookEvent::AgentFailed {
                generation,
                description: format!(
                    "Python agent generation {generation}: {}",
                    failure.description()
                )
                .into(),
            },
            agent::Report::Breakpoint { number } => HookEvent::Breakpoint {
                numbers: vec![number - 1],
            },
            agent::Report::Breakpoints { count, address } => {
                let mut bytes = vec![0; count * 8];
                if !stop.read(VirtualAddress::new(address), &mut bytes) {
                    return Err(format!(
                        "the Python agent's {count} breakpoint hits at {address:#x} are unreadable"
                    )
                    .into());
                }
                let numbers = bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|word| u64::from_le_bytes(*word).checked_sub(1))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        Arc::<str>::from("the Python agent reported breakpoint hit zero")
                    })?;

                HookEvent::Breakpoint { numbers }
            }
            agent::Report::StepEnded { number } => HookEvent::StepEnded {
                number: number - 1,
                returned: None,
            },
            agent::Report::StepReturned { len, address } => {
                let (number, returned) = read_step_returned(stop, address, len)?;
                HookEvent::StepEnded {
                    number,
                    returned: Some(returned),
                }
            }
            agent::Report::Evaluated { len, address } => {
                let (number, result) = read_evaluated(stop, address, len)?;
                HookEvent::Evaluated { number, result }
            }
            agent::Report::StepLost { number, reason } => HookEvent::StepIncomplete {
                number: number - 1,
                description: reason.description().into(),
            },
            agent::Report::StepCalls { number, callable } => self
                .reading()?
                .native_callee(stop, VirtualAddress::new(callable))?
                .map_or(HookEvent::Continue, |target| HookEvent::StepCalls {
                    number: number - 1,
                    target,
                }),
            agent::Report::Assigned { number, failure } => HookEvent::Assigned {
                number: number - 1,
                failure: failure.map(|failure| failure.description().into()),
            },
            agent::Report::Exception { bit, address } => HookEvent::Exception {
                filter: exceptions::filter(bit)
                    .ok_or_else(|| Arc::<str>::from("invalid Python agent exception report"))?,
                report: exceptions::read(stop, address)?,
            },
            agent::Report::ManagedHits { len, address } => {
                HookEvent::ManagedHits(read_managed_hits(stop, address, len)?)
            }
            agent::Report::LogBatch { len, address } => {
                HookEvent::LogBatch(read_log_batch(stop, address, len)?)
            }
            agent::Report::Bindings { len, address } => {
                HookEvent::Bindings(read_bindings(stop, address, len)?)
            }
            agent::Report::Paused => HookEvent::Paused,
        })
    }
}

fn read_evaluated(
    stop: &dyn RuntimeStop,
    address: u64,
    len: usize,
) -> Result<(u64, microscope_runtimes::runtime_model::RuntimeEvalResult), Arc<str>> {
    let mut bytes = vec![0; len];
    if !stop.read(VirtualAddress::new(address), &mut bytes) {
        return Err(format!("the Python agent's eval result at {address:#x} is unreadable").into());
    }
    let (number, ok, obj_id, text, type_name): (u64, u8, u64, String, String) =
        serde_json::from_slice(&bytes)
            .map_err(|error| Arc::<str>::from(format!("malformed Python eval result: {error}")))?;
    let number = number
        .checked_sub(1)
        .ok_or_else(|| Arc::<str>::from("the Python agent reported eval zero"))?;
    Ok((
        number,
        microscope_runtimes::runtime_model::RuntimeEvalResult {
            ok: ok != 0,
            object: (obj_id != 0).then_some(
                microscope_runtimes::runtime_model::InterpretedHandle::new(obj_id),
            ),
            text: Arc::from(text),
            type_name: Arc::from(type_name),
        },
    ))
}

fn read_step_returned(
    stop: &dyn RuntimeStop,
    address: u64,
    len: usize,
) -> Result<(u64, microscope_runtimes::runtime_model::RuntimeReturned), Arc<str>> {
    let mut bytes = vec![0; len];
    if !stop.read(VirtualAddress::new(address), &mut bytes) {
        return Err(format!(
            "the Python agent's return value report at {address:#x} is unreadable"
        )
        .into());
    }
    let (number, obj_id, function): (u64, u64, String) = serde_json::from_slice(&bytes)
        .map_err(|error| Arc::<str>::from(format!("malformed Python return report: {error}")))?;
    let number = number
        .checked_sub(1)
        .ok_or_else(|| Arc::<str>::from("the Python agent reported step return zero"))?;
    if obj_id == 0 {
        return Err("the Python agent reported a null return object".into());
    }
    Ok((
        number,
        microscope_runtimes::runtime_model::RuntimeReturned {
            function: Arc::from(function),
            object: microscope_runtimes::runtime_model::InterpretedHandle::new(obj_id),
        },
    ))
}

fn read_bindings(
    stop: &dyn RuntimeStop,
    address: u64,
    len: usize,
) -> Result<Vec<microscope_runtimes::runtime_model::ManagedBindingReport>, Arc<str>> {
    let mut bytes = vec![0; len];
    if !stop.read(VirtualAddress::new(address), &mut bytes) {
        return Err(
            format!("the Python agent's binding report at {address:#x} is unreadable").into(),
        );
    }
    let raw: Vec<(u64, u8, u32, Option<String>)> = serde_json::from_slice(&bytes)
        .map_err(|error| Arc::<str>::from(format!("malformed Python binding report: {error}")))?;
    raw.into_iter()
        .map(|(number, status, line, reason)| {
            let number = number.checked_sub(1).ok_or_else(|| {
                Arc::<str>::from("the Python agent reported breakpoint binding zero")
            })?;
            Ok(microscope_runtimes::runtime_model::ManagedBindingReport {
                number,
                bound: status != 0,
                line: (line > 0).then_some(line),
                reason: reason.map(Arc::from),
            })
        })
        .collect()
}

fn read_managed_hits(
    stop: &dyn RuntimeStop,
    address: u64,
    len: usize,
) -> Result<Vec<microscope_runtimes::runtime_model::ManagedHitReport>, Arc<str>> {
    let mut bytes = vec![0; len];
    if !stop.read(VirtualAddress::new(address), &mut bytes) {
        return Err(
            format!("the Python agent's managed hit report at {address:#x} is unreadable").into(),
        );
    }
    let raw: Vec<(u64, u64, Option<String>)> = serde_json::from_slice(&bytes)
        .map_err(|error| Arc::<str>::from(format!("malformed Python hit report: {error}")))?;
    raw.into_iter()
        .map(|(number, hit_count, cond_error)| {
            let number = number
                .checked_sub(1)
                .ok_or_else(|| Arc::<str>::from("the Python agent reported breakpoint hit zero"))?;
            Ok(microscope_runtimes::runtime_model::ManagedHitReport {
                number,
                hit_count,
                condition_error: cond_error.map(Arc::from),
            })
        })
        .collect()
}

fn read_log_batch(
    stop: &dyn RuntimeStop,
    address: u64,
    len: usize,
) -> Result<Vec<microscope_runtimes::runtime_model::ManagedLogEntry>, Arc<str>> {
    let mut bytes = vec![0; len];
    if !stop.read(VirtualAddress::new(address), &mut bytes) {
        return Err(format!("the Python agent's log batch at {address:#x} is unreadable").into());
    }
    let raw: Vec<(u64, u64, Vec<Vec<serde_json::Value>>)> = serde_json::from_slice(&bytes)
        .map_err(|error| Arc::<str>::from(format!("malformed Python log batch: {error}")))?;
    raw.into_iter()
        .map(|(number, hit_count, parts)| {
            let number = number
                .checked_sub(1)
                .ok_or_else(|| Arc::<str>::from("the Python agent reported logpoint zero"))?;
            let parts = parts
                .into_iter()
                .filter_map(|item| {
                    let kind = item.first()?.as_str()?;
                    match kind {
                        "t" => Some(microscope_runtimes::runtime_model::ManagedLogPart::Text(
                            Arc::from(item.get(1)?.as_str()?),
                        )),
                        "i" => Some(
                            microscope_runtimes::runtime_model::ManagedLogPart::Integer {
                                expression: Arc::from(item.get(1)?.as_str()?),
                                value: item.get(2)?.as_i64()?,
                            },
                        ),
                        "v" => Some(microscope_runtimes::runtime_model::ManagedLogPart::Value {
                            expression: Arc::from(item.get(1)?.as_str()?),
                            type_name: Arc::from(item.get(2)?.as_str()?),
                            value: Arc::from(item.get(3)?.as_str()?),
                        }),
                        "e" => Some(microscope_runtimes::runtime_model::ManagedLogPart::Error {
                            expression: Arc::from(item.get(1)?.as_str()?),
                            error: Arc::from(item.get(2)?.as_str()?),
                        }),
                        _ => None,
                    }
                })
                .collect();
            Ok(microscope_runtimes::runtime_model::ManagedLogEntry {
                number,
                hit_count,
                parts,
            })
        })
        .collect()
}

#[cfg(test)]
pub(super) fn command(
    stop: &dyn RuntimeStop,
    control: VirtualAddress,
    generations: (u64, u64),
    probes: &[agent::Probe<'_>],
    stepping: Option<agent::Step>,
    exceptions: u64,
    assignment: Option<agent::Assignment>,
) -> Result<Vec<RuntimeWrite>, Arc<str>> {
    command_with_eval(
        stop,
        control,
        generations,
        probes,
        stepping,
        (exceptions, None),
        (assignment, None),
    )
}

fn command_with_eval(
    stop: &dyn RuntimeStop,
    control: VirtualAddress,
    (previous, generation): (u64, u64),
    probes: &[agent::Probe<'_>],
    stepping: Option<agent::Step>,
    (exceptions, raised_filter): (u64, Option<&str>),
    (assignment, eval): (Option<agent::Assignment>, Option<agent::Eval>),
) -> Result<Vec<RuntimeWrite>, Arc<str>> {
    debug_assert!(
        exceptions & !(agent::RAISED | agent::UNCAUGHT | agent::USER_UNCAUGHT) == 0,
        "generation {generation}'s command stops at exceptions {exceptions:#b}, which no filter is"
    );
    debug_assert!(
        stepping.is_none_or(|(_, kind, ..)| matches!(
            kind,
            agent::INTO
                | agent::OVER
                | agent::OUT
                | agent::BACK
                | agent::NATIVE_INTO
                | agent::NATIVE_OVER
                | agent::NATIVE_OUT
        )),
        "generation {generation}'s command steps by kind {:?}, which the agent has not",
        stepping.map(|(_, kind, ..)| kind)
    );
    debug_assert!(
        stepping.is_none_or(|(number, ..)| number != 0),
        "generation {generation}'s command steps under number 0, which the hook reserves"
    );
    debug_assert!(
        assignment.as_ref().is_none_or(|(number, ..)| *number != 0),
        "generation {generation}'s command assigns under number 0, which the hook reserves"
    );
    debug_assert!(
        probes.iter().all(|&(_, _, number, ..)| number != 0),
        "generation {generation}'s command has a probe numbered 0, which the hook reserves"
    );
    if generation <= previous || !control.get().is_multiple_of(8) {
        return Err("the Python command sequence or alignment is invalid".into());
    }
    let mut header = [0; super::hook_abi::CONTROL_HEADER];
    if !stop.read(control, &mut header) {
        return Err("the Python command header cannot be read".into());
    }

    if &header[..8] != super::hook_abi::CONTROL_MAGIC
        || header[8..16] != previous.to_le_bytes()
        || header[20..24] != super::hook_abi::CONTROL_CAPACITY.to_le_bytes()
        || header[24..] != [0; 8]
    {
        return Err("the Python command header or acknowledged sequence changed".into());
    }

    let exc_value = raised_filter.map_or_else(
        || serde_json::json!(exceptions),
        |filter| serde_json::json!([exceptions, filter]),
    );
    let payload = match (assignment, eval) {
        (assignment, Some(eval)) => {
            serde_json::to_vec(&(generation, probes, stepping, exc_value, assignment, eval))
        }
        (Some(assignment), None) => {
            serde_json::to_vec(&(generation, probes, stepping, exc_value, assignment))
        }
        (None, None) => serde_json::to_vec(&(generation, probes, stepping, exc_value)),
    }
    .map_err(|failure| Arc::<str>::from(failure.to_string()))?;
    let length = u32::try_from(payload.len())
        .ok()
        .filter(|length| *length <= super::hook_abi::CONTROL_CAPACITY)
        .ok_or_else(|| {
            Arc::<str>::from("the Python configuration exceeds its bounded command slot")
        })?;
    let mut writes = Vec::new();

    // Write payload and length before updating the generation word so the
    // in-process sequence reader only observes a fully written command.
    for (offset, bytes) in [
        (super::hook_abi::CONTROL_HEADER as u64, payload),
        (16, length.to_le_bytes().to_vec()),
        (8, generation.to_le_bytes().to_vec()),
    ] {
        let address = control
            .checked_add(offset)
            .ok_or_else(|| Arc::<str>::from("the Python command address overflows"))?;
        let mut expected = vec![0; bytes.len()];
        if !stop.read(address, &mut expected) {
            return Err("the Python command slot cannot be read".into());
        }
        writes.push(RuntimeWrite {
            address,
            expected,
            bytes,
        });
    }

    Ok(writes)
}

#[cfg(test)]
pub(super) fn ticket(
    layout: &PythonLayout,
    runtime: VirtualAddress,
    plan: &injection::Plan,
) -> Arc<dyn AgentRequestTicket> {
    tickets(layout, runtime, std::slice::from_ref(plan))
}

fn tickets(
    layout: &PythonLayout,
    runtime: VirtualAddress,
    plans: &[injection::Plan],
) -> Arc<dyn AgentRequestTicket> {
    let entries = plans
        .iter()
        .map(|plan| {
            let [path, pending, _] = &plan.writes;
            debug_assert!(
                path.bytes.last() == Some(&0),
                "the script path written at {:#x} for thread {} is not terminated",
                path.address,
                plan.thread
            );
            debug_assert_eq!(
                path.expected.len(),
                path.bytes.len(),
                "the script path at {:#x} for thread {} expects other bytes than it writes",
                path.address,
                plan.thread
            );
            debug_assert!(
                pending.bytes == 1_i32.to_le_bytes(),
                "the write at {:#x} for thread {} sets no pending request",
                pending.address,
                plan.thread
            );
            debug_assert_eq!(
                pending.expected.len(),
                4,
                "the pending flag at {:#x} for thread {} is not an int",
                pending.address,
                plan.thread
            );
            TicketEntry {
                state: plan.state,
                path: path.clone(),
                pending: pending.clone(),
            }
        })
        .collect();
    Arc::new(Ticket {
        layout: layout.clone(),
        runtime,
        entries,
    })
}

#[derive(Debug)]
struct TicketEntry {
    state: threads::ThreadState,
    path: RuntimeWrite,
    pending: RuntimeWrite,
}

/// Tracks pending PEP 768 injections across one or more threads so every unread
/// slot is verified and cleared safely on acknowledgment or cancellation without
/// clobbering a recycled thread state or another tool's request.
#[derive(Debug)]
struct Ticket {
    layout: PythonLayout,
    runtime: VirtualAddress,
    entries: Vec<TicketEntry>,
}

impl AgentRequestTicket for Ticket {
    fn retire(
        &self,
        stop: &dyn RuntimeStop,
        proof: AgentRetirementProof,
    ) -> Result<AgentRetirement, Arc<str>> {
        let mut budget = microscope_core::inspection::InspectionBudget::new(
            microscope_core::InspectionLimits::default(),
        );
        let charge = values::Budget::new(&mut budget);
        let reader = objects::Reader {
            stop,
            layout: &self.layout,
            charge: Some(&charge),
            blocks: None,
        };

        let (states, gaps) = threads::thread_states(&reader, self.runtime)?;
        if let Some(gap) = gaps.into_iter().next() {
            return Err(gap);
        }

        let mut writes = Vec::new();
        for entry in &self.entries {
            let mut same = states
                .iter()
                .filter(|state| state.address == entry.state.address);
            let Some(state) = same.next() else {
                continue;
            };
            if same.next().is_some()
                || state.interpreter_state != entry.state.interpreter_state
                || state.native != entry.state.native
            {
                return Err("the Python request's thread-state identity changed".into());
            }

            let pending = reader.bytes(entry.pending.address, 4)?;
            if pending != [0; 4] && pending != 1_i32.to_le_bytes() {
                return Err("the Python pending request flag is invalid".into());
            }

            let path = reader.bytes(entry.path.address, entry.path.bytes.len() as u64)?;
            let ours = path == entry.path.bytes;
            let partial_ours = proof == AgentRetirementProof::Unresumed
                && path
                    .iter()
                    .zip(entry.path.expected.iter().zip(&entry.path.bytes))
                    .all(|(held, (before, after))| held == before || held == after);

            if proof == AgentRetirementProof::Unresumed && !partial_ours {
                return Err("the unresumed Python script slot has an unowned change".into());
            }
            if proof != AgentRetirementProof::Unresumed && !ours && path.first() != Some(&0) {
                return Err("another request replaced the Python script slot".into());
            }

            if pending == [0; 4] && proof == AgentRetirementProof::Cancel {
                return Ok(AgentRetirement::Unconfirmed);
            }

            if pending != [0; 4] {
                if !ours && !partial_ours {
                    return Err("the pending Python request is not owned".into());
                }
                writes.push(RuntimeWrite {
                    address: entry.pending.address,
                    expected: pending,
                    bytes: vec![0; 4],
                });
            }

            if let Some(&first) = path.first()
                && first != 0
            {
                writes.push(RuntimeWrite {
                    address: entry.path.address,
                    expected: vec![first],
                    bytes: vec![0],
                });
            }
        }

        Ok(AgentRetirement::Retired(writes))
    }
}
