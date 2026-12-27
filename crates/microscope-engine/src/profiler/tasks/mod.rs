//! Periodic task and thread snapshotter that briefly observes a running process
//! to capture async/goroutine wait stacks and thread labels.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use super::RecordError;
use crate::capture::records::{Truncation, role_number};
use crate::debug_info::DebugInfo;
pub(super) use crate::process_atlas::{InterpretedWait, LiveStop, ProcessAccess};
use crate::runtime_model::{self, RuntimeStop};
use crate::{
    Debugger, DebuggerHandle, ExecutionContext, FrameKind, ModuleId, ModuleImage, ProcessId,
    Program, StackFrameId, StopContext, StopId, TaskSnapshot, TaskState, TypeInfo, TypeReference,
    UnwindTermination,
};

const MOST_TASKS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub noun: &'static str,
    pub number: u64,

    pub state: String,

    pub labels: Option<String>,

    pub frames: Vec<WaitFrame>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitFrame {
    Code { address: u64, role: u8 },

    Awaited(String),

    Interpreted(InterpretedWait),

    Truncated(Truncation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub object: u64,
    pub noun: &'static str,
    pub number: u64,
    pub labels: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reads {
    pub tasks: bool,

    pub threads: bool,
}

pub type Labels = Vec<(Arc<str>, Arc<str>)>;

pub const THREAD: &str = "thread";

const SAMPLED: &str = "sampled";

const NOT_ASLEEP: &str = "it was not asleep in a system call";

const UNREAD_LIVE: &str = "frames not read live: ";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub located: Vec<Located>,
    pub waiting: Vec<Waiting>,

    pub problems: Vec<String>,

    pub notes: Vec<String>,

    pub changed: u64,

    pub changed_threads: Vec<u64>,

    pub thread_labels: Vec<(u32, Labels)>,

    pub unmapped_code: Vec<u64>,
}

impl Snapshot {
    fn note_empty_tasks(&mut self, seen: usize) {
        if seen == 0 && self.problems.is_empty() && self.notes.is_empty() {
            self.notes.push(
                "no tasks were discovered; the program may have none, or its runtime may be \
                 unsupported or unreachable at this snapshot"
                    .to_owned(),
            );
        }
    }
}

pub struct Snapshotter {
    access: ProcessAccess,
    program: Program,

    thread_pointers: BTreeMap<(u64, u64), u64>,

    runtimes: BTreeMap<crate::ModuleImageId, Vec<Detected>>,

    tls: crate::backend::RunningTls,

    kept: RefCell<BTreeMap<(crate::ModuleImageId, u64, u64), Kept>>,

    files: ThreadsFiles,
}

type ThreadsFiles = BTreeMap<u64, crate::backend::ThreadFiles>;

const MOST_KEPT_THREADS: usize = 256;

const EXITED: &str = "it exited";

fn keep_files(files: &mut ThreadsFiles, pid: u32, threads: &[u64], most: usize) {
    let kept = threads.get(..most).unwrap_or(threads);
    files.retain(|tid, files| kept.binary_search(tid).is_ok() && files.live());
    for &tid in kept {
        if !files.contains_key(&tid)
            && let Ok(tid32) = u32::try_from(tid)
            && let Ok(opened) = crate::backend::ThreadFiles::open(pid, tid32)
        {
            files.insert(tid, opened);
        }
    }
}

fn open_unkept(
    pid: u32,
    tid: u64,
    start: Option<u64>,
) -> Result<crate::backend::ThreadFiles, Arc<str>> {
    let tid32 = u32::try_from(tid).map_err(|_| Arc::<str>::from("thread has no 32-bit OS id"))?;
    let opened = crate::backend::ThreadFiles::open(pid, tid32)
        .map_err(|error| Arc::from(error.to_string()))?;
    if start != Some(opened.start()) {
        return Err(EXITED.into());
    }
    Ok(opened)
}

#[derive(Debug)]
struct Kept {
    switches: (u64, u64),
    asleep: crate::backend::Asleep,
    frames: Vec<runtime_model::InterpretedFrame>,
}

trait ThreadState {
    fn asleep(&self) -> std::io::Result<Option<crate::backend::Asleep>>;
    fn switches(&self) -> std::io::Result<(u64, u64)>;
}

impl ThreadState for crate::backend::ThreadFiles {
    fn asleep(&self) -> std::io::Result<Option<crate::backend::Asleep>> {
        Self::asleep(self)
    }

    fn switches(&self) -> std::io::Result<(u64, u64)> {
        Self::switches(self)
    }
}

fn quiet_state(
    thread: &impl ThreadState,
) -> Result<(crate::backend::Asleep, (u64, u64)), Arc<str>> {
    let io = |error: std::io::Error| Arc::<str>::from(error.to_string());
    let asleep = thread.asleep().map_err(io)?.ok_or(NOT_ASLEEP)?;
    let switches = thread.switches().map_err(io)?;
    Ok((asleep, switches))
}

type Detected = Result<Arc<dyn runtime_model::RuntimeModel>, runtime_model::Unbound>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedCode {
    pub start: u64,
    pub end: u64,
    pub image: crate::ModuleImageId,
    pub bias: crate::LoadBias,
    pub generated: bool,
}

fn code_at(
    code: &[MappedCode],
    image: crate::ModuleImageId,
    address: crate::VirtualAddress,
) -> runtime_model::CodeAt {
    let at = address.get();
    match code
        .iter()
        .find(|piece| piece.start <= at && at < piece.end)
    {
        Some(piece) if piece.generated => runtime_model::CodeAt::Generated,
        Some(piece) if piece.image == image => {
            runtime_model::CodeAt::Image(piece.bias.wrapping_unload(address))
        }
        _ => runtime_model::CodeAt::Other,
    }
}

impl Snapshotter {
    pub fn with_access(
        access: ProcessAccess,
        program: &Path,
        debug_files: &crate::DebugFileOptions,
    ) -> Result<Self, RecordError> {
        let _span = crate::span!("task snapshot load");
        let pid = access.pid();
        let program = Program::load(program, debug_files)
            .map_err(|error| RecordError::Program(error.to_string()))?
            .keeping_modules();
        Ok(Self {
            access,
            program,
            thread_pointers: BTreeMap::new(),
            runtimes: BTreeMap::new(),
            tls: crate::backend::RunningTls::new(pid),
            kept: RefCell::default(),
            files: BTreeMap::new(),
        })
    }

    const fn pid(&self) -> u32 {
        self.access.pid()
    }

    pub fn take(
        &mut self,
        reads: Reads,
        modules: &[(crate::LoadedModule, DebugInfo)],
    ) -> Result<Snapshot, crate::Error> {
        let _span = crate::span!("task snapshot");
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(self.read(reads, modules))
                })
                .join()
                .unwrap_or_else(|_| Err(crate::Error::RequestCancelled))
        })
    }

    async fn read(
        &mut self,
        reads: Reads,
        modules: &[(crate::LoadedModule, DebugInfo)],
    ) -> Result<Snapshot, crate::Error> {
        let pid = self.pid();
        let _held = crate::backend::reaped::REAPED.hold(pid);
        let debugger = Debugger::for_program(self.program.clone())?;
        let handle = debugger.handle();

        let read = match handle.observe_process(ProcessId::new(u64::from(pid))).await {
            Ok(stop) => {
                let mut read = read(&handle, stop, reads).await;
                if reads.threads
                    && let Ok(snapshot) = &mut read
                {
                    self.label_threads(modules, snapshot);
                }

                read
            }
            Err(error) => Err(error),
        };

        let detached = debugger.shutdown().await;
        let read = read?;
        detached?;
        Ok(read)
    }
}

fn thread_start(pid: u32, tid: u64) -> Option<u64> {
    u32::try_from(tid).map_or_else(
        |_| {
            i32::try_from(pid)
                .ok()
                .and_then(crate::backend::process_start_time)
        },
        |tid32| {
            crate::backend::thread_start_time(
                crate::model::Pid::new(pid),
                crate::model::Tid::new(tid32),
            )
        },
    )
}

async fn read(
    handle: &DebuggerHandle,
    stop: StopId,
    reads: Reads,
) -> Result<Snapshot, crate::Error> {
    let mut snapshot = Snapshot::default();
    if reads.tasks {
        read_tasks(handle, stop, &mut snapshot, !reads.threads).await?;
    }

    if reads.threads {
        read_threads(handle, stop, &mut snapshot).await?;
    }

    Ok(snapshot)
}

async fn read_threads(
    handle: &DebuggerHandle,
    stop: StopId,
    snapshot: &mut Snapshot,
) -> Result<(), crate::Error> {
    let state = handle.snapshot().await?;
    for thread in state.threads.iter() {
        let context = StopContext {
            stop,
            execution: ExecutionContext::Thread(thread.id),
            frame: StackFrameId::INNERMOST,
        };

        match handle.at(context).backtrace().await {
            Ok(backtrace) => snapshot.waiting.push(Waiting {
                noun: THREAD,
                number: thread.id.get(),
                state: SAMPLED.to_owned(),
                labels: None,
                frames: frames(&backtrace, Vec::new()),
            }),
            Err(error) => snapshot
                .problems
                .push(format!("{THREAD} {}: {error}", thread.id)),
        }
    }

    Ok(())
}

async fn read_tasks(
    handle: &DebuggerHandle,
    stop: StopId,
    snapshot: &mut Snapshot,
    alone: bool,
) -> Result<(), crate::Error> {
    let mut images = BTreeMap::new();
    let mut cursor = None;
    let mut seen = 0;
    let mut notes = Vec::new();
    loop {
        let page = handle.tasks(cursor, 256).await?;
        snapshot
            .problems
            .extend(page.gaps.iter().map(ToString::to_string));
        notes.extend(page.notes.iter().map(ToString::to_string));
        snapshot
            .located
            .extend(page.tasks.iter().filter_map(|task| {
                Some(Located {
                    object: task.object?.get(),
                    noun: task.noun,
                    number: task.id.number,
                    labels: labels(task),
                })
            }));

        for task in page.tasks.iter().filter(|task| waits(task)) {
            let context = StopContext {
                stop,
                execution: ExecutionContext::Task(task.id),
                frame: StackFrameId::INNERMOST,
            };

            match handle.at(context).backtrace().await {
                Ok(backtrace) => {
                    let mut futures = Vec::new();
                    for frame in backtrace.frames.iter() {
                        if let FrameKind::Awaited { ty, .. } = frame.kind {
                            futures.push(future_name(handle, &mut images, frame.module, ty).await);
                        }
                    }

                    snapshot.waiting.push(Waiting {
                        noun: task.noun,
                        number: task.id.number,
                        state: state(task),
                        labels: labels(task),
                        frames: frames(&backtrace, futures),
                    });
                }
                Err(error) => snapshot
                    .problems
                    .push(format!("{} {}: {error}", task.noun, task.id)),
            }
        }

        seen += page.tasks.len();
        match page.next {
            Some(next) if seen < MOST_TASKS => cursor = Some(next),
            Some(_) => {
                snapshot
                    .problems
                    .push(format!("only the first {MOST_TASKS} tasks were read"));
                return Ok(());
            }
            None => {
                if alone {
                    if seen == 0 && snapshot.problems.is_empty() && !notes.is_empty() {
                        snapshot.notes.extend(notes);
                    }
                    snapshot.note_empty_tasks(seen);
                }
                return Ok(());
            }
        }
    }
}

async fn future_name(
    handle: &DebuggerHandle,
    images: &mut BTreeMap<ModuleId, Option<Arc<ModuleImage>>>,
    module: Option<ModuleId>,
    ty: TypeReference,
) -> String {
    let image = match module {
        Some(module) => {
            if let std::collections::btree_map::Entry::Vacant(entry) = images.entry(module) {
                entry.insert(handle.loaded_module_image(module).await.ok());
            }

            images.get(&module).cloned().flatten()
        }
        None => None,
    };

    let name = image
        .filter(|image| image.id() == ty.image)
        .and_then(|image| image.type_info(ty).map(TypeInfo::qualified_name))
        .unwrap_or_else(|| "a future".to_owned());
    format!("awaiting {name}")
}

const fn waits(task: &TaskSnapshot) -> bool {
    !task.internal
        && matches!(
            task.state,
            TaskState::Runnable | TaskState::Blocked | TaskState::Unknown(_)
        )
}

fn state(task: &TaskSnapshot) -> String {
    state_text(task.detail.as_deref(), &task.state)
}

fn state_text(detail: Option<&str>, state: &TaskState) -> String {
    detail.map_or_else(
        || {
            match state {
                TaskState::Running => "running",
                TaskState::Runnable => "runnable",
                TaskState::Blocked => "blocked",
                TaskState::Exited => "exited",
                TaskState::Unknown(_) => "unknown",
            }
            .to_owned()
        },
        str::to_owned,
    )
}

fn labels(task: &TaskSnapshot) -> Option<String> {
    label_text(&task.labels)
}

fn label_text(labels: &[(Arc<str>, Arc<str>)]) -> Option<String> {
    (!labels.is_empty()).then(|| {
        labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn frames(backtrace: &crate::Backtrace, futures: Vec<String>) -> Vec<WaitFrame> {
    let mut futures = futures.into_iter();
    let mut frames = Vec::with_capacity(backtrace.frames.len() + 1);

    let mut exact = true;

    for frame in backtrace.frames.iter() {
        let recorded = frame
            .recorded
            .as_ref()
            .filter(|_| matches!(frame.kind, FrameKind::Inline | FrameKind::Physical));
        if let Some(recorded) = recorded {
            frames.push(WaitFrame::Interpreted(InterpretedWait::of(Some(recorded))));
        }
        let role = role_number(if recorded.is_some() {
            crate::CodeRole::Interpreter
        } else {
            frame.role
        });
        match frame.kind {
            FrameKind::Inline | FrameKind::TailCall => {}

            FrameKind::Interpreted { .. } => {
                frames.push(WaitFrame::Interpreted(InterpretedWait::of(
                    frame.recorded.as_ref(),
                )));
            }
            FrameKind::Physical => {
                if let Some(instruction) = frame.instruction {
                    let address = instruction.get();
                    let address = if exact {
                        address
                    } else {
                        address.wrapping_sub(1)
                    };

                    frames.push(WaitFrame::Code { address, role });
                }

                exact = false;
            }
            FrameKind::Signal => {
                if let Some(instruction) = frame.instruction {
                    frames.push(WaitFrame::Code {
                        address: instruction.get(),
                        role,
                    });
                }

                exact = true;
            }
            FrameKind::Async { .. } => {
                if let Some(instruction) = frame.instruction {
                    frames.push(WaitFrame::Code {
                        address: instruction.get(),
                        role,
                    });
                }
            }
            FrameKind::Awaited { .. } => {
                let name = futures.next().unwrap_or_else(|| "awaiting a future".into());
                frames.push(WaitFrame::Awaited(name));
            }
        }
    }

    if let Some(reason) = truncation(&backtrace.termination) {
        frames.push(WaitFrame::Truncated(reason));
    }

    frames
}

const fn truncation(termination: &UnwindTermination) -> Option<Truncation> {
    Some(match termination {
        UnwindTermination::Complete => return None,
        UnwindTermination::NoUnwindInfo { .. } => Truncation::NoUnwindInfo,
        UnwindTermination::ModuleNotFound { .. } => Truncation::UnmappedAddress,
        UnwindTermination::InvalidCaller { .. } | UnwindTermination::CycleDetected => {
            Truncation::InvalidCaller
        }
        UnwindTermination::UnresolvedStackSwitch { .. } => Truncation::StackSwitch,
        UnwindTermination::BrokenAwaitChain { .. } => Truncation::AwaitChainEnded,
        UnwindTermination::DepthLimit => Truncation::DepthLimit,
        UnwindTermination::UnsupportedUnwindInfo { .. }
        | UnwindTermination::CorruptUnwindInfo { .. }
        | UnwindTermination::RegisterUnavailable { .. }
        | UnwindTermination::MemoryReadFailed { .. }
        | UnwindTermination::StackNotSaved { .. } => Truncation::Unreadable,
    })
}

const LIVE_STACK_BYTES: u64 = 1 << 20;

const LIVE_FRAMES: usize = 512;

#[derive(Debug)]
pub enum Live {
    Taken(Snapshot),

    Exited,
}

impl Snapshotter {
    pub fn take_live(
        &mut self,
        reads: Reads,
        modules: &[(crate::LoadedModule, DebugInfo)],
        code: &[MappedCode],
    ) -> Live {
        let _span = crate::span!("live task snapshot");
        let mut snapshot = Snapshot::default();
        let pid = self.pid();
        if exited(pid) {
            self.files.clear();
            return Live::Exited;
        }

        if modules.is_empty() {
            snapshot
                .problems
                .push("the recording has not seen the program's mappings yet".to_owned());
            return Live::Taken(snapshot);
        }

        let threads = self.access.threads();
        let starts = self.thread_starts(&threads);
        let learning = self.learn_thread_pointers(&starts);
        let pointers = starts
            .iter()
            .filter_map(|(&tid, &start)| Some((tid, *self.thread_pointers.get(&(tid, start))?)))
            .collect();
        self.kept
            .get_mut()
            .retain(|&(_, tid, start), _| starts.get(&tid) == Some(&start));
        let unwinding = modules
            .iter()
            .map(|(loaded, info)| crate::unwind::UnwindModule {
                loaded: *loaded,
                image: &info.image,
                unwind: info.unwind.as_ref(),
            })
            .collect::<Vec<_>>();
        let mut unlearned = BTreeSet::new();
        let mut seen = 0;

        for (loaded, info) in modules.iter().filter(|(loaded, _)| loaded.window.is_none()) {
            let stop = LiveStop::with_access_threads_and_tls(
                self.access.clone(),
                loaded.load_bias,
                threads.clone(),
                &pointers,
                Some(&self.tls),
            );

            let detected = self.runtimes.entry(info.image.id()).or_insert_with(|| {
                let image: Arc<dyn runtime_model::RuntimeImage + Send + Sync> =
                    Arc::clone(&info.image) as _;
                crate::runtime_extensions::detect_runtimes(&image)
            });

            for model in detected.iter() {
                match model {
                    Ok(model) => {
                        let live = LiveRuntime {
                            image: &info.image,
                            stop: &stop,
                            modules: &unwinding,
                            code,
                            model: model.as_ref(),
                            starts: &starts,
                            kept: &self.kept,
                            files: &self.files,
                        };

                        if reads.tasks {
                            seen += live.read(&mut snapshot, !reads.threads);
                        }

                        if reads.threads {
                            live.threads(&mut snapshot);
                            label(model.as_ref(), &stop, &mut snapshot);
                        }
                    }
                    Err(unbound) => snapshot.problems.push(unbound.reason.to_string()),
                }
            }

            unlearned.append(&mut stop.take_unlearned());
        }

        if !unlearned.is_empty() {
            let threads = unlearned
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let why = learning
                .err()
                .unwrap_or_else(|| "the C library does not list them".into());
            snapshot.problems.push(format!(
                "the tasks of threads {threads} are not read: their thread pointers are unknown: {why}"
            ));
        }

        if reads.tasks && !reads.threads {
            snapshot.note_empty_tasks(seen);
        }

        if exited(pid) {
            Live::Exited
        } else {
            Live::Taken(snapshot)
        }
    }

    fn label_threads(
        &mut self,
        modules: &[(crate::LoadedModule, DebugInfo)],
        snapshot: &mut Snapshot,
    ) {
        let threads = self.access.threads();
        let pointers = BTreeMap::new();

        for (loaded, info) in modules.iter().filter(|(loaded, _)| loaded.window.is_none()) {
            let stop = LiveStop::with_access_threads_and_tls(
                self.access.clone(),
                loaded.load_bias,
                threads.clone(),
                &pointers,
                None,
            );

            let detected = self.runtimes.entry(info.image.id()).or_insert_with(|| {
                let image: Arc<dyn runtime_model::RuntimeImage + Send + Sync> =
                    Arc::clone(&info.image) as _;
                crate::runtime_extensions::detect_runtimes(&image)
            });

            for model in detected.iter().flatten() {
                label(model.as_ref(), &stop, snapshot);
            }
        }
    }

    fn thread_starts(&mut self, threads: &[crate::ThreadId]) -> BTreeMap<u64, u64> {
        let pid = self.pid();
        let tids: Vec<u64> = threads.iter().map(|thread| thread.get()).collect();
        keep_files(&mut self.files, pid, &tids, MOST_KEPT_THREADS);
        tids.iter()
            .filter_map(|&tid| {
                let start = self
                    .files
                    .get(&tid)
                    .map_or_else(|| thread_start(pid, tid), |files| Some(files.start()));
                Some((tid, start?))
            })
            .collect()
    }

    fn learn_thread_pointers(&mut self, started: &BTreeMap<u64, u64>) -> Result<(), String> {
        if started
            .iter()
            .all(|(&tid, &start)| self.thread_pointers.contains_key(&(tid, start)))
        {
            return Ok(());
        }

        let listed = self
            .access
            .running_thread_pointers()?
            .into_iter()
            .collect::<BTreeMap<_, _>>();

        self.thread_pointers.clear();

        for (&tid, &start) in started {
            if let Some(pointer) = listed.get(&tid) {
                self.thread_pointers.insert((tid, start), *pointer);
            }
        }

        Ok(())
    }
}

fn label(model: &dyn runtime_model::RuntimeModel, stop: &LiveStop<'_>, snapshot: &mut Snapshot) {
    let Some(task_rt) = model.task_runtime() else {
        return;
    };
    let labels = task_rt.thread_labels(stop);
    snapshot
        .problems
        .extend(labels.gaps.iter().map(ToString::to_string));
    snapshot
        .thread_labels
        .extend(labels.value.into_iter().filter_map(|labels| {
            Some((
                stop.access().capture_thread_id(labels.thread)?,
                labels.labels,
            ))
        }));
}

pub fn exited(pid: u32) -> bool {
    crate::backend::process_exited(crate::model::Pid::new(pid))
}

struct LivePages<'a> {
    stop: &'a LiveStop<'a>,

    start: u64,
    pages: BTreeMap<u64, Option<Box<[u8; PAGE]>>>,
}

const PAGE: usize = 4096;

impl LivePages<'_> {
    fn page(&mut self, page: u64) -> Option<&[u8; PAGE]> {
        let stop = self.stop;
        self.pages
            .entry(page)
            .or_insert_with(|| {
                let mut bytes = Box::new([0; PAGE]);
                stop.read(crate::VirtualAddress::new(page), &mut bytes[..])
                    .then_some(bytes)
            })
            .as_deref()
    }

    fn unchanged(&self) -> bool {
        self.pages.iter().all(|(&page, bytes)| {
            let mut again = [0; PAGE];
            let read = self.stop.read(crate::VirtualAddress::new(page), &mut again);
            bytes
                .as_ref()
                .map_or(!read, |bytes| read && **bytes == again)
        })
    }
}

impl crate::unwind::MemoryReader for LivePages<'_> {
    fn read_u64(&mut self, address: crate::VirtualAddress) -> Option<u64> {
        let address = address.get();
        let end = address.checked_add(8)?;
        if address < self.start || end > self.start.saturating_add(LIVE_STACK_BYTES) {
            return None;
        }

        let mut word = [0; 8];
        for (index, byte) in word.iter_mut().enumerate() {
            let at = address + index as u64;
            let page = at & !(PAGE as u64 - 1);
            *byte = *self.page(page)?.get(usize::try_from(at - page).ok()?)?;
        }

        Some(u64::from_le_bytes(word))
    }
}

struct LiveRuntime<'a> {
    image: &'a Arc<ModuleImage>,
    stop: &'a LiveStop<'a>,
    modules: &'a [crate::unwind::UnwindModule<'a>],
    code: &'a [MappedCode],
    model: &'a dyn runtime_model::RuntimeModel,

    starts: &'a BTreeMap<u64, u64>,
    kept: &'a RefCell<BTreeMap<(crate::ModuleImageId, u64, u64), Kept>>,

    files: &'a ThreadsFiles,
}

impl LiveRuntime<'_> {
    fn read(&self, snapshot: &mut Snapshot, alone: bool) -> usize {
        let Some(task_rt) = self.model.task_runtime() else {
            return 0;
        };
        if let Some(reason) = task_rt.tasks_unsupported() {
            if alone && snapshot.problems.is_empty() {
                snapshot.notes.push(reason.to_owned());
            }
            return 0;
        }
        let noun = task_rt.task_noun();
        let mut start = 0;
        let mut seen = 0;
        loop {
            let page = task_rt.tasks(self.stop, start, 256, false);
            snapshot
                .problems
                .extend(page.gaps.iter().map(ToString::to_string));
            seen += page.value.tasks.len();

            for task in &page.value.tasks {
                let labels = label_text(&task.labels);
                if task.locator != 0 {
                    snapshot.located.push(Located {
                        object: task.locator,
                        noun,
                        number: task.number,
                        labels: labels.clone(),
                    });
                }

                if !live_waits(task) {
                    continue;
                }

                match self.frames(task) {
                    Ok(Some(frames)) => snapshot.waiting.push(Waiting {
                        noun,
                        number: task.number,
                        state: state_text(task.detail.as_deref(), &task.state),
                        labels,
                        frames,
                    }),
                    Ok(None) => snapshot.changed += 1,
                    Err(error) => snapshot
                        .problems
                        .push(format!("{noun} {}: {error}", task.number)),
                }
            }

            match page.value.next {
                Some(next) if snapshot.located.len() < MOST_TASKS => start = next,
                Some(_) => {
                    snapshot
                        .problems
                        .push(format!("only the first {MOST_TASKS} tasks were read"));
                    return seen;
                }
                None => return seen,
            }
        }
    }

    fn threads(&self, snapshot: &mut Snapshot) {
        if self
            .model
            .jit_code()
            .is_some_and(runtime_model::JitCodeRuntime::owns_generated_code)
        {
            self.published(snapshot);
            return;
        }
        let Some(stacks) = self
            .model
            .interpreted_runtime()
            .and_then(|interp| interp.interpreted(self.stop))
        else {
            return;
        };

        snapshot
            .problems
            .extend(stacks.gaps.iter().map(ToString::to_string));

        for thread in &stacks.value.threads {
            let frames = stacks.value.frames_of(thread);
            if !stacks.value.whole(thread) {
                snapshot.changed += 1;
                continue;
            }

            snapshot.waiting.push(Waiting {
                noun: THREAD,
                number: thread.thread.get(),
                state: SAMPLED.to_owned(),
                labels: None,
                frames: frames
                    .iter()
                    .map(|frame| WaitFrame::Interpreted(InterpretedWait::of_frame(frame)))
                    .collect(),
            });
        }
    }

    fn published(&self, snapshot: &mut Snapshot) {
        let stop = self.stop;
        let image = self.image.id();
        let unmapped = RefCell::new(BTreeSet::new());
        let code = |address: crate::VirtualAddress| {
            let at = address.get();
            if !self
                .code
                .iter()
                .any(|piece| piece.start <= at && at < piece.end)
            {
                unmapped.borrow_mut().insert(at);
            }
            code_at(self.code, image, address)
        };
        let mut unread: BTreeMap<Arc<str>, Vec<u64>> = BTreeMap::new();
        let Some(jit) = self.model.jit_code() else {
            return;
        };
        for &thread in &stop.threads {
            if jit.thread_holding(stop, thread).is_none() {
                continue;
            }
            let number = thread.get();
            let read = self.published_thread(number, &code);
            match read {
                Ok(Some(frames)) if frames.is_empty() => {}
                Ok(Some(frames)) => snapshot.waiting.push(Waiting {
                    noun: THREAD,
                    number,
                    state: SAMPLED.to_owned(),
                    labels: None,
                    frames: frames
                        .iter()
                        .map(|frame| WaitFrame::Interpreted(InterpretedWait::of_frame(frame)))
                        .collect(),
                }),
                Ok(None) => {
                    snapshot.changed += 1;
                    snapshot.changed_threads.push(number);
                }
                Err(reason) => unread.entry(reason).or_default().push(number),
            }
        }
        snapshot.unmapped_code.extend(unmapped.into_inner());
        let unread: Vec<String> = unread
            .into_iter()
            .map(|(reason, threads)| {
                let threads = threads
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("threads {threads}: {reason}")
            })
            .collect();
        if !unread.is_empty() {
            snapshot
                .problems
                .insert(0, format!("{UNREAD_LIVE}{}", unread.join("; ")));
        }
    }

    /// Walks a running thread's interpreted frames without stopping it,
    /// bracketing the walk with `/proc/<pid>/task/<tid>/syscall` and
    /// context-switch counts so torn reads are discarded.
    fn published_thread(
        &self,
        tid: u64,
        code: &dyn Fn(crate::VirtualAddress) -> runtime_model::CodeAt,
    ) -> Result<Option<Vec<runtime_model::InterpretedFrame>>, Arc<str>> {
        let stop = self.stop;
        let stack = stop.stack(tid)?;
        let start = self.starts.get(&tid).copied();
        let opened;
        let files = if let Some(files) = self.files.get(&tid) {
            files
        } else {
            opened = open_unkept(stop.pid(), tid, start)?;
            &opened
        };
        let io = |error: std::io::Error| Arc::<str>::from(error.to_string());

        let (asleep, before) = quiet_state(files)?;
        let key = start.map(|start| (self.image.id(), tid, start));
        let kept = key.and_then(|key| {
            self.kept
                .borrow()
                .get(&key)
                .filter(|kept| kept.asleep == asleep && kept.switches == before)
                .map(|kept| kept.frames.clone())
        });
        if let Some(frames) = kept {
            return Ok(Some(frames));
        }
        let thread = runtime_model::LiveThread {
            thread: crate::ThreadId::new(tid),
            stack_pointer: asleep.stack_pointer,
            stack,
            code,
        };
        let read = self
            .model
            .jit_code()
            .and_then(|jit| jit.live_frames(stop, &thread));
        let again = files.asleep().map_err(io)?;
        let after = files.switches().map_err(io)?;
        if again.as_ref() != Some(&asleep) || after != before {
            return Ok(None);
        }
        let frames = match read {
            None | Some(runtime_model::LiveFrames::None) => Vec::new(),
            Some(runtime_model::LiveFrames::Frames(frames)) => frames,
            Some(runtime_model::LiveFrames::Unread(reason)) => return Err(reason),
        };
        if let Some(key) = key {
            self.kept.borrow_mut().insert(
                key,
                Kept {
                    switches: after,
                    asleep,
                    frames: frames.clone(),
                },
            );
        }
        Ok(Some(frames))
    }

    /// Unwinds a parked task optimistically without stopping the process,
    /// re-reading touched 4 KiB stack pages or double-walking future chains
    /// and rechecking task context to reject torn reads.
    fn frames(&self, task: &runtime_model::RuntimeTask) -> Result<Option<Vec<WaitFrame>>, String> {
        let task_ref = runtime_model::TaskRef {
            number: task.number,
            locator: (task.locator != 0).then_some(task.locator),
        };

        let context = || {
            self.model
                .task_runtime()
                .map_or(Ok(None), |tasks| tasks.task_context(self.stop, task_ref))
        };
        let first = context().map_err(|error| error.to_string())?;

        let frames = match &first {
            None
            | Some(
                runtime_model::TaskContext::OnThread(_) | runtime_model::TaskContext::Ended(_),
            ) => return Ok(None),
            Some(runtime_model::TaskContext::Saved {
                registers,
                after_call,
            }) => {
                let Some((frames, pages)) = self.parked(registers, *after_call) else {
                    return Ok(None);
                };

                if !pages.unchanged() {
                    return Ok(None);
                }

                frames
            }
            Some(runtime_model::TaskContext::Interpreted { frames, end }) => {
                let mut waits: Vec<WaitFrame> = frames
                    .iter()
                    .map(|frame| WaitFrame::Interpreted(InterpretedWait::of_frame(frame)))
                    .collect();
                if end.is_some() {
                    waits.push(WaitFrame::Truncated(Truncation::AwaitChainEnded));
                }

                waits
            }
            Some(runtime_model::TaskContext::Suspended { future, ty }) => {
                let walk =
                    || runtime_model::futures::walk(self.image.as_ref(), self.stop, *future, *ty);
                let chain = walk();
                if walk() != chain {
                    return Ok(None);
                }

                self.awaits(&chain)
            }
        };

        let again = context().map_err(|error| error.to_string())?;
        Ok(same_context(first.as_ref(), again.as_ref()).then_some(frames))
    }

    fn parked(
        &self,
        registers: &crate::unwind::RegisterFile,
        after_call: bool,
    ) -> Option<(Vec<WaitFrame>, LivePages<'_>)> {
        let target = self.image.target();
        let mut pages = LivePages {
            stop: self.stop,
            start: registers.get(crate::unwind::stack_pointer(target.architecture))?,
            pages: BTreeMap::new(),
        };

        let registers: Vec<_> = registers.iter().collect();
        let (unwound, end) = crate::unwind::sample::unwind_memory(
            self.modules,
            target,
            &registers,
            &mut pages,
            LIVE_FRAMES,
        );
        let mut frames: Vec<WaitFrame> = unwound
            .iter()
            .enumerate()
            .map(|(index, frame)| WaitFrame::Code {
                address: frame
                    .address
                    .get()
                    .wrapping_sub(u64::from(index == 0 && after_call)),
                role: role_number(frame.role),
            })
            .collect();

        if let crate::unwind::sample::StackEnd::Truncated(reason, _) = end {
            frames.push(WaitFrame::Truncated(reason));
        }

        Some((frames, pages))
    }

    fn awaits(&self, chain: &runtime_model::futures::AwaitChain) -> Vec<WaitFrame> {
        use runtime_model::futures::{AsyncFrameKind, ChainEnd};
        let bias = self.stop.bias;
        let mut frames = Vec::with_capacity(chain.frames.len() + 1);

        for frame in &chain.frames {
            match &frame.kind {
                AsyncFrameKind::Coroutine { state, .. } => {
                    let functions = self.image.coroutine_functions(frame.ty.id);
                    let role = functions
                        .first()
                        .map_or(crate::CodeRole::Ordinary, |function| function.info().role);
                    if let Some(address) =
                        crate::backend::resume_address(self.image, &functions, *state)
                    {
                        frames.push(WaitFrame::Code {
                            address: bias.wrapping_load(address).get(),
                            role: role_number(role),
                        });
                    }
                }
                AsyncFrameKind::Leaf => {
                    let name = self
                        .image
                        .type_info(frame.ty)
                        .map_or_else(|| "a future".to_owned(), TypeInfo::qualified_name);
                    frames.push(WaitFrame::Awaited(format!("awaiting {name}")));
                }
            }
        }

        let reason = match chain.end {
            ChainEnd::Leaf | ChainEnd::Unresumed | ChainEnd::Finished => None,
            ChainEnd::NoAwaitee | ChainEnd::Broken(_) => Some(Truncation::AwaitChainEnded),
            ChainEnd::TooDeep => Some(Truncation::DepthLimit),
            ChainEnd::Cycle => Some(Truncation::InvalidCaller),
        };

        frames.extend(reason.map(WaitFrame::Truncated));
        frames
    }
}

fn same_context(
    first: Option<&runtime_model::TaskContext>,
    again: Option<&runtime_model::TaskContext>,
) -> bool {
    use runtime_model::TaskContext;
    match (first, again) {
        (
            Some(TaskContext::Saved {
                registers,
                after_call,
            }),
            Some(TaskContext::Saved {
                registers: other,
                after_call: other_call,
            }),
        ) => registers == other && after_call == other_call,
        (
            Some(TaskContext::Suspended { future, ty }),
            Some(TaskContext::Suspended {
                future: other,
                ty: other_ty,
            }),
        ) => future == other && ty == other_ty,
        (
            Some(TaskContext::Interpreted { frames, end }),
            Some(TaskContext::Interpreted {
                frames: other,
                end: other_end,
            }),
        ) => frames == other && end == other_end,
        _ => false,
    }
}

const fn live_waits(task: &runtime_model::RuntimeTask) -> bool {
    !task.internal
        && !task.stackless
        && task.thread.is_none()
        && matches!(
            task.state,
            TaskState::Runnable | TaskState::Blocked | TaskState::Unknown(_)
        )
}

#[cfg(test)]
mod tests;
