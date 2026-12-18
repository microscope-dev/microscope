use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::*;
use crate::runtime_model::{
    AgentFailure, AgentRequestTicket, AgentRetirement, AgentRetirementProof, Arming, HookEvent,
    HookPlace, PreparedAgentRequest, RuntimeAgent, RuntimeStop, RuntimeWrite, TargetProcessId,
};

const LEADER: Pid = Pid::new(5000);
const OTHER: Pid = Pid::new(5001);
const ENTRY: u64 = 0x60;
const LIBRARY_BIAS: u64 = 0x7300_0000;
const REPORT: u64 = LIBRARY_BIAS + 0x100;
const CONTROL: u64 = LIBRARY_BIAS + 0x200;
const SLOT: u64 = 0x9000;

pub(super) const AGENT_LIBRARY: &str = "/tmp/agent/hook.so";

#[derive(Debug)]
pub(super) struct LoggedFiles {
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl LoggedFiles {
    pub(super) const fn new(log: Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        Self { log }
    }

    pub(super) fn log(&self, entry: String) {
        self.log.lock().expect("the log").push(entry);
    }
}

impl AgentFiles for LoggedFiles {
    fn library(&self) -> std::result::Result<&str, Arc<str>> {
        Ok(AGENT_LIBRARY)
    }

    fn script(&mut self, generation: u64, _source: &str) -> std::result::Result<String, Arc<str>> {
        self.log(format!("file {generation}"));
        Ok(format!("/tmp/agent/agent-{generation}.py"))
    }

    fn anchor(&mut self, thread: Pid) -> std::result::Result<(), Arc<str>> {
        self.log(format!("anchor {thread}"));
        Ok(())
    }

    fn acknowledge(&mut self, generation: u64) -> std::result::Result<(), Arc<str>> {
        self.log(format!("drop file {generation}"));
        Ok(())
    }

    fn close(&mut self) -> std::result::Result<(), Arc<str>> {
        self.log("close files".to_owned());
        Ok(())
    }

    fn close_after_target_exit(&mut self) -> std::result::Result<(), Arc<str>> {
        self.log("remove files".to_owned());
        Ok(())
    }
}

type Log = Arc<Mutex<Vec<String>>>;

fn log(log: &Log, entry: String) {
    log.lock().expect("the log").push(entry);
}

#[derive(Default)]
struct Kernel {
    running: BTreeSet<Pid>,
    stepping: BTreeSet<Pid>,
    stop_requested: BTreeSet<Pid>,
    interrupted: BTreeSet<Pid>,
}

struct Run {
    harness: WatchHarness,
    kernel: Kernel,
    calls: Vec<String>,
}

impl Run {
    fn new(harness: WatchHarness) -> Self {
        Self {
            harness,
            kernel: Kernel::default(),
            calls: Vec::new(),
        }
    }

    fn take_calls(&mut self) {
        for call in self.harness.trace().take_actions() {
            let mut words = call.split(' ');
            let verb = words.next().unwrap_or_default();
            let pid = words
                .next()
                .and_then(|pid| pid.parse().ok())
                .map(|id: i32| Pid::new(u64::from(id.unsigned_abs())));
            match (verb, pid) {
                ("continue" | "continue_to_syscall", Some(pid)) => {
                    self.kernel.running.insert(pid);
                }
                ("step", Some(pid)) => {
                    self.kernel.running.insert(pid);
                    self.kernel.stepping.insert(pid);
                }
                ("request_stop", Some(pid)) => {
                    self.kernel.stop_requested.insert(pid);
                }
                ("interrupt", Some(pid)) => {
                    self.kernel.interrupted.insert(pid);
                }
                ("read" | "write" | "write_word", _) => continue,
                _ => {}
            }
            self.calls.push(call);
        }
    }

    fn wait(&mut self, status: WaitEvent) {
        let pid = status.pid();
        self.kernel.running.remove(&pid);
        self.kernel.stepping.remove(&pid);
        self.kernel.interrupted.remove(&pid);
        self.harness.controller.handle_wait(status);
        self.take_calls();
    }

    fn program_stop(&mut self, status: WaitEvent) {
        let pid = status.pid();
        if self.kernel.stop_requested.remove(&pid) {
            self.harness.trace().queued_stops.borrow_mut().insert(pid);
        }
        self.wait(status);
    }

    fn is_stopped(&self) -> bool {
        self.harness
            .controller
            .session
            .inferior()
            .is_some_and(|inferior| inferior.run.stop().is_some())
    }

    fn signal_info(&self, pid: Pid, code: i32) {
        let mut registers = self.harness.trace().registers_of(pid);
        registers[debug_registers::STATUS_REGISTER] = debug_registers::STATUS_IDLE;
        self.harness
            .trace()
            .registers
            .borrow_mut()
            .insert(pid, registers);
        let sender = (code == crate::target::events::SI_TKILL)
            .then(|| i32::try_from(std::process::id()).expect("pid fits"));
        self.harness.trace().siginfo.borrow_mut().insert(
            pid,
            SignalMetadata {
                code,
                sender,
                fault_address: None,
            },
        );
    }

    fn settle(&mut self) {
        self.take_calls();
        for _ in 0..64 {
            let queued = self.harness.trace().unreaped.borrow_mut().pop_first();
            let running = |set: &BTreeSet<Pid>, kernel: &Kernel| {
                set.iter().copied().find(|pid| kernel.running.contains(pid))
            };

            let sigstop = Signal::sigstop(self.harness.trace().target().os);
            if let Some((pid, status)) = queued {
                if status == WaitEvent::Stopped(pid, sigstop) {
                    self.signal_info(pid, crate::target::events::SI_TKILL);
                }
                self.wait(status);
            } else if let Some(pid) = self.kernel.stepping.first().copied() {
                self.signal_info(pid, crate::target::events::TRAP_TRACE);
                self.program_stop(WaitEvent::Stopped(pid, Signal::SIGTRAP));
            } else if let Some(pid) = running(&self.kernel.stop_requested, &self.kernel) {
                self.kernel.stop_requested.remove(&pid);
                self.signal_info(pid, crate::target::events::SI_TKILL);
                self.wait(WaitEvent::Stopped(pid, sigstop));
            } else if let Some(pid) = running(&self.kernel.interrupted, &self.kernel) {
                self.wait(WaitEvent::PtraceEvent(
                    pid,
                    Signal::SIGTRAP,
                    crate::target::events::EVENT_STOP,
                ));
            } else {
                return;
            }
        }
        panic!("the controller never settles: {:#?}", self.calls);
    }

    fn snapshot(&self) -> StateSnapshot {
        self.harness.controller.snapshot()
    }

    fn stop_id(&self) -> StopId {
        match self.snapshot().inferior {
            InferiorState::Stopped { stop_id, .. } => stop_id,
            _ => StopId::new(1),
        }
    }

    fn process(&self) -> ProcessId {
        match self.snapshot().inferior {
            InferiorState::Stopped { process_id, .. }
            | InferiorState::Running { process_id, .. }
            | InferiorState::Exited { process_id, .. }
            | InferiorState::Detached { process_id } => process_id,
            InferiorState::NotStarted => ProcessId::new(LEADER.get()),
        }
    }

    fn pause(&mut self) -> Reader {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        let process_id = self.process();
        send(
            &mut self.harness,
            Request::Control(crate::protocol::ControlRequest::Pause { process_id, reply }),
        );
        reader(receiver)
    }

    fn resume(&mut self) -> Reader {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        let process_id = self.process();
        let stop_id = self.stop_id();
        send(
            &mut self.harness,
            Request::Control(crate::protocol::ControlRequest::Continue {
                process_id,
                stop_id,
                scope: ResumeScope::Process(process_id),
                exception: ExceptionDisposition::Pass,
                reply,
            }),
        );
        reader(receiver)
    }
}

#[derive(Debug)]
struct ScriptedAgent {
    log: Log,
    entries: [ImageAddress; 1],
    thread: Mutex<Option<crate::ThreadId>>,
    refusal: Mutex<Option<Arc<str>>>,
    pending: Arc<AtomicBool>,
    generation: Mutex<u64>,
    scripted: Mutex<u64>,
}

fn arming_sites(arming: &Arming<'_>) -> String {
    arming
        .breakpoints
        .iter()
        .map(|arm| arm.number.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

impl RuntimeAgent for ScriptedAgent {
    fn library(&self) -> Vec<u8> {
        b"hook".to_vec()
    }

    fn control_symbol(&self) -> &'static str {
        "microscope_control"
    }

    fn entries(&self) -> &[ImageAddress] {
        &self.entries
    }

    fn eligible_thread(
        &self,
        _stop: &dyn RuntimeStop,
        _preferred: Option<crate::ThreadId>,
        _arming: &Arming<'_>,
    ) -> std::result::Result<crate::ThreadId, AgentFailure> {
        (*self.thread.lock().expect("the script")).ok_or(AgentFailure::NoThread)
    }

    fn script(
        &self,
        _stop: &dyn RuntimeStop,
        _library: &str,
        generation: u64,
        _process: TargetProcessId,
        _arming: &Arming<'_>,
    ) -> std::result::Result<String, Arc<str>> {
        *self.scripted.lock().expect("the script") = generation;
        Ok("source".to_owned())
    }

    fn inject(
        &self,
        _stop: &dyn RuntimeStop,
        script: &str,
        thread: crate::ThreadId,
        arming: &Arming<'_>,
    ) -> std::result::Result<PreparedAgentRequest, AgentFailure> {
        let refusal = self.refusal.lock().expect("the script").clone();
        if let Some(reason) = refusal {
            log(&self.log, "inject refused".to_owned());
            return Err(AgentFailure::Refused(reason));
        }

        log(
            &self.log,
            format!("inject {script} on {thread} [{}]", arming_sites(arming)),
        );
        *self.generation.lock().expect("the script") = *self.scripted.lock().expect("the script");
        self.pending.store(true, Ordering::SeqCst);
        Ok(PreparedAgentRequest {
            writes: vec![RuntimeWrite {
                address: VirtualAddress::new(SLOT),
                expected: vec![0; 8],
                bytes: 1_u64.to_le_bytes().to_vec(),
            }],
            ticket: Arc::new(Ticket {
                log: Arc::clone(&self.log),
                pending: Arc::clone(&self.pending),
            }),
            bootstrapped: false,
        })
    }

    fn command(
        &self,
        _stop: &dyn RuntimeStop,
        control: VirtualAddress,
        previous: u64,
        generation: u64,
        arming: &Arming<'_>,
    ) -> std::result::Result<Vec<RuntimeWrite>, Arc<str>> {
        let refusal = self.refusal.lock().expect("the script").clone();
        if let Some(reason) = refusal {
            log(&self.log, "command refused".to_owned());
            return Err(reason);
        }

        log(
            &self.log,
            format!(
                "command {previous}->{generation} [{}]",
                arming_sites(arming)
            ),
        );
        *self.generation.lock().expect("the script") = generation;
        Ok(vec![RuntimeWrite {
            address: control,
            expected: vec![0; 8],
            bytes: generation.to_le_bytes().to_vec(),
        }])
    }

    fn process_scope_required(&self) -> bool {
        false
    }
}

#[derive(Debug)]
struct Ticket {
    log: Log,
    pending: Arc<AtomicBool>,
}

impl AgentRequestTicket for Ticket {
    fn retire(
        &self,
        _stop: &dyn RuntimeStop,
        proof: AgentRetirementProof,
    ) -> std::result::Result<AgentRetirement, Arc<str>> {
        let pending = self.pending.swap(false, Ordering::SeqCst);
        let outcome = if pending {
            "withdrawn"
        } else if proof == AgentRetirementProof::Cancel {
            self.pending.store(false, Ordering::SeqCst);
            log(&self.log, format!("retire {proof:?}: unconfirmed"));
            return Ok(AgentRetirement::Unconfirmed);
        } else {
            "retired"
        };

        log(&self.log, format!("retire {proof:?}: {outcome}"));
        Ok(AgentRetirement::Retired(Vec::new()))
    }
}

struct Session {
    run: Run,
    agent: Arc<ScriptedAgent>,
    runtime: Arc<ScriptedRuntime>,
}

fn exported(id: u32, name: &str, address: u64) -> crate::SymbolInfo {
    crate::SymbolInfo {
        id: crate::SymbolId::new(id),
        name: name.into(),
        address: ImageAddress::new(address - LIBRARY_BIAS),
        kind: crate::SymbolKind::Function,
        binding: crate::SymbolBinding::Global,
        exported: true,
        extent: None,
        storage: None,
        role: crate::CodeRole::Ordinary,
    }
}

impl Session {
    fn new(personality: TargetPersonality) -> Self {
        let mut run = Run::new(watch_harness_with(2, personality));
        let agent = Arc::new(ScriptedAgent {
            log: Arc::clone(&run.harness.trace().agent_log),
            entries: [ImageAddress::new(ENTRY)],
            thread: Mutex::new(Some(debug_thread_id(OTHER))),
            refusal: Mutex::new(None),
            pending: Arc::new(AtomicBool::new(false)),
            generation: Mutex::new(0),
            scripted: Mutex::new(0),
        });
        let runtime = scripted_runtime(
            &run.harness,
            ScriptedRuntime {
                agent: Some(Arc::clone(&agent) as _),
                internal: vec![HookPlace::Companion("microscope_report")],
                ..ScriptedRuntime::default()
            },
        );

        let library = PathBuf::from(AGENT_LIBRARY);
        run.harness
            .trace()
            .libraries
            .borrow_mut()
            .insert(library.clone(), (crate::LoadBias::new(LIBRARY_BIAS), true));
        run.harness.trace().library_symbols.borrow_mut().insert(
            library,
            vec![
                exported(0, "microscope_report", REPORT),
                exported(1, "microscope_control", CONTROL),
            ],
        );
        crate::control::libraries::refresh_libraries(&mut run.harness.controller)
            .expect("the agent's library loads");

        let mut session = Self {
            run,
            agent,
            runtime,
        };
        session.forget();
        session
    }

    fn forget(&mut self) {
        self.run.take_calls();
        self.run.calls.clear();
        self.run.harness.published();
        self.agent.log.lock().expect("the log").clear();
    }

    fn add(&mut self, line: u64) -> Reader {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        send(
            &mut self.run.harness,
            Request::Control(crate::protocol::ControlRequest::AddBreakpoint {
                spec: BreakpointSpec::Source {
                    path: "app.scripted".into(),
                    line: crate::LineNumber::new(line).expect("a line"),
                },
                options: Box::default(),
                reply,
            }),
        );
        self.run.settle();
        reader(receiver)
    }

    fn remove(&mut self, id: u64) -> Reader {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        send(
            &mut self.run.harness,
            Request::Control(crate::protocol::ControlRequest::RemoveBreakpoint {
                id: BreakpointId::new(id),
                reply,
            }),
        );
        self.run.settle();
        reader(receiver)
    }

    fn resume(&mut self) -> Reader {
        let mut resumed = self.run.resume();
        self.run.settle();
        let said = resumed();
        Box::new(move || said.clone())
    }

    fn pause(&mut self) -> Reader {
        let mut paused = self.run.pause();
        self.run.settle();
        let said = paused();
        Box::new(move || said.clone())
    }

    fn resume_leader(&mut self) -> Reader {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        let process_id = self.run.process();
        let stop_id = self.run.stop_id();
        send(
            &mut self.run.harness,
            Request::Control(crate::protocol::ControlRequest::Continue {
                process_id,
                stop_id,
                scope: ResumeScope::Thread(debug_thread_id(LEADER)),
                exception: ExceptionDisposition::Pass,
                reply,
            }),
        );
        self.run.settle();
        reader(receiver)
    }

    fn report(&mut self, address: u64, event: HookEvent) {
        if self.run.is_stopped() {
            let _ = self.resume()();
        }
        self.runtime.reports(Ok(event));
        self.run.harness.trace().set_trap_pc(OTHER, address);
        self.run
            .signal_info(OTHER, crate::target::events::SI_KERNEL);
        self.run
            .program_stop(WaitEvent::Stopped(OTHER, Signal::SIGTRAP));
        self.run.settle();
    }

    fn agent_reports(&mut self, failure: Option<&str>, stale: bool) {
        self.agent.pending.store(false, Ordering::SeqCst);
        let newest = *self.agent.generation.lock().expect("the script");
        let generation = if stale {
            newest.saturating_sub(1)
        } else {
            newest
        };
        let event = failure.map_or(HookEvent::Armed { generation }, |description| {
            HookEvent::AgentFailed {
                generation,
                description: description.into(),
            }
        });
        self.report(REPORT, event);
    }

    fn alarm(&mut self) {
        let _ = crate::control::runtime_agents::agent_timeout(
            &mut self.run.harness.controller,
            Instant::now() + Duration::from_secs(6),
        );
        self.run.settle();
    }

    fn detach(&mut self) -> Reader {
        if let Some(inferior) = self.run.harness.controller.session.inferior_mut() {
            inferior.origin = InferiorOrigin::Attached;
        }
        let (reply, receiver) = tokio::sync::oneshot::channel();
        send(&mut self.run.harness, Request::Shutdown { reply });
        self.run.settle();
        reader(receiver)
    }

    fn exit(&mut self) {
        for pid in [OTHER, LEADER] {
            self.run
                .harness
                .controller
                .handle_wait(WaitEvent::Exited(pid, 0));
            self.run.take_calls();
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Step {
    Add(u64),

    Remove(u64),
    Continue,

    ContinueLeader,
    Pause,

    Take,

    Ack,

    StaleAck,

    StaleFailure,

    Failure,

    Alarm,

    Entry,

    Thread(bool),

    Refuse(bool),
}

#[derive(Debug, Clone, Copy)]
enum End {
    Detach,
    Exit,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (1..=3_u64).prop_map(Step::Add),
        2 => (1..=3_u64).prop_map(Step::Remove),
        3 => Just(Step::Continue),
        1 => Just(Step::ContinueLeader),
        2 => Just(Step::Pause),
        2 => Just(Step::Take),
        4 => Just(Step::Ack),
        1 => Just(Step::StaleAck),
        1 => Just(Step::StaleFailure),
        1 => Just(Step::Failure),
        2 => Just(Step::Alarm),
        1 => Just(Step::Entry),
        1 => any::<bool>().prop_map(Step::Thread),
        1 => any::<bool>().prop_map(Step::Refuse),
    ]
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Newest {
    #[default]
    Reported,
    Outstanding,

    Expired,
}

#[derive(Debug, Default)]
struct Agent {
    published: BTreeMap<u64, (BTreeSet<u64>, bool)>,
    newest: Option<u64>,
    state: Newest,

    live: bool,

    held: BTreeSet<u64>,

    scripts: BTreeSet<u64>,

    files: bool,
}

struct Case {
    session: Session,
    agent: Agent,

    breakpoints: BTreeMap<u64, (u64, u64)>,
    next_breakpoint: u64,
    next_site: u64,

    acknowledged: bool,
}

fn published(entry: &str) -> Option<(u64, bool)> {
    let source = entry
        .strip_prefix("inject /tmp/agent/agent-")
        .and_then(|rest| rest.split_once(".py"))
        .map(|(generation, _)| (generation, true));
    let command = || {
        entry
            .strip_prefix("command ")
            .and_then(|rest| rest.split_once("->"))
            .and_then(|(_, rest)| rest.split_once(' '))
            .map(|(generation, _)| (generation, false))
    };
    source
        .or_else(command)
        .map(|(generation, source)| (generation.parse().expect("a generation"), source))
}

fn sites(text: &str) -> BTreeSet<u64> {
    let inside = text
        .rsplit_once('[')
        .and_then(|(_, rest)| rest.strip_suffix(']'))
        .expect("a logged request names its sites");
    inside
        .split_whitespace()
        .map(|number| number.parse().expect("a site number"))
        .collect()
}

impl Case {
    fn new(personality: TargetPersonality) -> Self {
        Self {
            session: Session::new(personality),
            agent: Agent::default(),
            breakpoints: BTreeMap::new(),
            next_breakpoint: 1,
            next_site: 0,
            acknowledged: false,
        }
    }

    fn read_log(&mut self) {
        let logged = std::mem::take(&mut *self.session.agent.log.lock().expect("the log"));
        for entry in logged {
            if let Some((generation, source)) = published(&entry) {
                self.agent
                    .published
                    .insert(generation, (sites(&entry), source));
                self.agent.newest = Some(generation);
                self.agent.state = Newest::Outstanding;
            } else if let Some(generation) = entry.strip_prefix("file ") {
                self.agent
                    .scripts
                    .insert(generation.parse().expect("a generation"));
            } else if let Some(generation) = entry.strip_prefix("drop file ") {
                let generation = generation.parse().expect("a generation");
                assert!(
                    self.agent.scripts.remove(&generation),
                    "generation {generation}'s file dropped twice"
                );
            } else if entry.starts_with("create files") {
                self.agent.files = true;
            }
        }
        assert!(
            self.agent.scripts.len() <= 1,
            "two source requests are outstanding: {:?}",
            self.agent.scripts
        );
    }

    fn running(&self) -> bool {
        !self.session.run.is_stopped()
    }

    fn source_outstanding(&self) -> bool {
        self.agent.state != Newest::Reported
            && self
                .agent
                .newest
                .and_then(|newest| self.agent.published.get(&newest))
                .is_some_and(|(_, source)| *source)
    }

    fn pending(&self) -> Vec<(u64, u64, Option<String>)> {
        let snapshot = self.session.run.snapshot();
        self.breakpoints
            .values()
            .map(|&(id, site)| {
                let breakpoint = snapshot
                    .breakpoints
                    .iter()
                    .find(|breakpoint| breakpoint.id.get() == id)
                    .expect("the breakpoint is listed");
                let reason = breakpoint
                    .pending_locations
                    .first()
                    .map(|pending| pending.reason.to_string());
                (id, site, reason)
            })
            .collect()
    }

    fn agent_can_report(&self, failure: bool) -> bool {
        let Some((_, source)) = self
            .agent
            .newest
            .and_then(|newest| self.agent.published.get(&newest))
        else {
            return false;
        };
        (*source && (self.agent.state != Newest::Reported || failure)) || self.agent.live
    }

    fn apply(&mut self, step: Step) {
        let before = self.pending();
        let stopped_before = self.session.run.is_stopped();
        self.acknowledged = false;

        match step {
            Step::Add(line) => {
                if self.breakpoints.contains_key(&line) {
                    return;
                }
                let said = self.session.add(line)();
                assert_eq!(said, "ok", "adding at line {line}");
                self.breakpoints
                    .insert(line, (self.next_breakpoint, self.next_site));
                self.next_breakpoint += 1;
                self.next_site += 1;
            }
            Step::Remove(line) => {
                let Some((id, _)) = self.breakpoints.remove(&line) else {
                    return;
                };
                let said = self.session.remove(id)();
                assert_eq!(said, "ok", "removing breakpoint {id}");
            }
            Step::Continue => {
                if self.running() {
                    return;
                }
                let said = self.session.resume()();
                assert_eq!(said, "ok", "continuing");
            }
            Step::ContinueLeader => self.continue_leader(),
            Step::Pause => {
                if !self.running() {
                    return;
                }
                let said = self.session.pause()();
                assert_eq!(said, "ok", "pausing");
            }
            Step::Take => {
                if !self.session.agent.pending.load(Ordering::SeqCst) {
                    return;
                }
                if !self.running() {
                    self.session.resume()();
                }
                self.session.agent.pending.store(false, Ordering::SeqCst);
            }
            Step::Ack | Step::StaleAck | Step::Failure | Step::StaleFailure => {
                self.report(step, &before);
            }
            Step::Alarm => {
                let expires = self.agent.state == Newest::Outstanding && self.running();
                self.session.alarm();
                if expires {
                    self.agent.state = Newest::Expired;
                    assert!(!self.running(), "a timeout stops the program");
                }
            }
            Step::Entry => {
                let trapped = self
                    .session
                    .run
                    .harness
                    .inferior()
                    .traps
                    .breakpoints
                    .contains_key(&VirtualAddress::new(ENTRY));
                if !trapped {
                    return;
                }
                self.session
                    .report(ENTRY, crate::runtime_model::HookEvent::AgentEntry);
            }
            Step::Thread(present) => {
                *self.session.agent.thread.lock().expect("the script") =
                    present.then(|| debug_thread_id(OTHER));
            }
            Step::Refuse(refusing) => {
                *self.session.agent.refusal.lock().expect("the script") =
                    refusing.then(|| "scripted refusal".into());
            }
        }

        self.read_log();
        self.check(step, stopped_before);
    }

    fn continue_leader(&mut self) {
        if self.running() {
            return;
        }
        let refused = self.source_outstanding();
        let said = self.session.resume_leader()();
        if refused {
            assert!(
                said.starts_with("RuntimeResumeUnsupported"),
                "a thread-only continue with a source request outstanding: {said}"
            );
            assert!(!self.running(), "a refused continue ran the program");
        } else {
            assert_eq!(said, "ok", "a thread-only continue");
            let said = self.session.pause()();
            assert_eq!(said, "ok", "pausing the leader");
        }
    }

    fn report(&mut self, step: Step, before: &[(u64, u64, Option<String>)]) {
        let failure = matches!(step, Step::Failure | Step::StaleFailure);
        if !self.agent_can_report(failure) {
            return;
        }
        let newest = self.agent.newest.expect("a request was published");
        let stale = matches!(step, Step::StaleAck | Step::StaleFailure);
        if stale && !self.agent.published.contains_key(&(newest - 1)) {
            return;
        }

        self.session
            .agent_reports(failure.then_some("scripted failure"), stale);

        if stale {
            assert_eq!(
                self.pending(),
                before,
                "a stale report changed what is pending"
            );
        } else if failure {
            self.agent.live = false;
            self.agent.held.clear();
            self.agent.state = Newest::Reported;
        } else {
            self.agent.live = true;
            self.agent.held.clone_from(&self.agent.published[&newest].0);
            self.agent.state = Newest::Reported;
            self.acknowledged = true;
        }
    }

    fn check(&self, step: Step, stopped_before: bool) {
        let pending = self.pending();
        for (id, site, reason) in &pending {
            assert!(
                reason.is_some() || self.agent.held.contains(site),
                "after {step:?}, breakpoint {id} is ready, but the agent holds only sites {:?}",
                self.agent.held
            );
        }

        if self.acknowledged
            && self.agent.state == Newest::Reported
            && let Some(newest) = self.agent.newest
        {
            let wanted: BTreeSet<u64> = pending.iter().map(|&(_, site, _)| site).collect();
            if self.agent.published[&newest].0 == wanted {
                assert!(
                    pending.iter().all(|(_, _, reason)| reason.is_none()),
                    "the agent acknowledged every site, yet some are pending: {pending:?}"
                );
            }
        }

        let alarm = self
            .session
            .run
            .harness
            .controller
            .agent_deadline()
            .is_some();
        let expected = self.agent.state == Newest::Outstanding && self.running();
        assert_eq!(
            alarm, expected,
            "after {step:?} (stopped before: {stopped_before}), whether the alarm is set: {:?}",
            self.agent
        );
    }

    fn end(mut self, end: End) {
        match end {
            End::Exit => {
                self.session.exit();
                let logged = std::mem::take(&mut *self.session.agent.log.lock().expect("the log"));
                assert_eq!(
                    logged
                        .iter()
                        .filter(|entry| *entry == "remove files")
                        .count(),
                    usize::from(self.agent.files),
                    "an exit removes the agent's files once: {logged:?}"
                );
            }
            End::Detach => {
                *self.session.agent.refusal.lock().expect("the script") = None;
                let taken =
                    self.source_outstanding() && !self.session.agent.pending.load(Ordering::SeqCst);
                let said = self.session.detach()();
                let logged = std::mem::take(&mut *self.session.agent.log.lock().expect("the log"));
                assert!(
                    !self.session.agent.pending.load(Ordering::SeqCst),
                    "a detach left a source request in its slot: {logged:?}"
                );
                if taken {
                    assert!(
                        said.contains("unconfirmed"),
                        "a detach after a thread took the source request: {said}"
                    );
                    assert!(
                        !logged
                            .iter()
                            .any(|entry| entry.starts_with("drop file") || entry == "close files"),
                        "a detach removed files a running handler needs: {logged:?}"
                    );
                } else {
                    assert_eq!(said, "ok", "detaching: {logged:?}");
                    assert_eq!(
                        logged.iter().any(|entry| entry == "close files"),
                        self.agent.files,
                        "a detach closes the agent's files: {logged:?}"
                    );
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        ..ProptestConfig::default()
    })]

    #[test]
    fn the_controller_agrees_with_its_agent(
        steps in prop::collection::vec(step(), 1..32),
        detach in any::<bool>(),
    ) {
        let mut case = Case::new(TargetPersonality::LinuxPtrace);
        for step in steps {
            case.apply(step);
        }
        case.end(if detach { End::Detach } else { End::Exit });
    }

    #[test]
    fn the_controller_agrees_with_its_agent_on_darwin_mach(
        steps in prop::collection::vec(step(), 1..32),
        detach in any::<bool>(),
    ) {
        let mut case = Case::new(TargetPersonality::DarwinMach);
        for step in steps {
            case.apply(step);
        }
        case.end(if detach { End::Detach } else { End::Exit });
    }
}
