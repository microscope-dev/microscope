//! OS-neutral multi-process follow policy, shared group settings, handover
//! queue, and executable runtime detection (ELF and Mach-O).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::backend::{ControllerJoin, ControllerMessage, Executable};
use crate::control::Controller;
use crate::debug_info::DebugInfo;
use crate::target::signals::Signal;
use crate::target::traits::{LiveTraceOps, TargetRead};
use crate::{
    Catchpoint, DebuggerEvent, ExecutionId, FollowMode, FollowPolicy, ModuleImage, ProcessId,
    Result, StopId,
};

#[allow(
    dead_code,
    reason = "fields are consumed by the Linux handover queue in backend::linux::follow"
)]
pub struct Transfer {
    pub(crate) child: ProcessId,
    pub(crate) parent: ProcessId,
    pub(crate) vfork: bool,
    pub(crate) program: Option<(Executable, DebugInfo)>,
    pub(crate) launched: bool,
}

/// Platform-specific sink for ptrace fork/demote handovers (implemented by
/// Linux's `backend::linux::follow::HandoverQueue`; omitted on macOS where
/// `MacosGroupHub` receives child handoffs directly via Mach ports).
pub trait HandoverSink: Send + Sync {
    fn transfer(&self, transfer: Transfer);
    fn demote(&self, pid: ProcessId, parent: Option<ProcessId>, launched: bool, program: PathBuf);
}

#[cfg(test)]
#[derive(Default)]
struct TestHandoverSink(Mutex<Vec<(ProcessId, ProcessId, bool)>>);

#[cfg(test)]
impl HandoverSink for TestHandoverSink {
    fn transfer(&self, transfer: Transfer) {
        let _ = (&transfer.program, transfer.launched);
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push((
            transfer.child,
            transfer.parent,
            transfer.vfork,
        ));
    }

    fn demote(
        &self,
        _pid: ProcessId,
        _parent: Option<ProcessId>,
        _launched: bool,
        _program: PathBuf,
    ) {
    }
}

pub struct Following {
    pub(crate) policy: Policy,
    handovers: Option<Arc<dyn HandoverSink>>,
    #[cfg(test)]
    test_forks: Option<Arc<TestHandoverSink>>,
    settings: Mutex<Settings>,
}

#[derive(Clone, Default)]
struct Settings {
    revision: u64,
    signals: BTreeMap<Signal, crate::SignalPolicy>,
    exception_stops: Option<crate::ExceptionStops>,
    exec_stops: Option<bool>,
    step_runtime: Option<crate::StepRuntime>,
    step_skips: Option<crate::StepSkips>,
    views: Option<Arc<crate::view::ViewSet>>,
    views_enabled: Option<bool>,
    catchpoints: BTreeMap<crate::CatchpointId, crate::Catchpoint>,
    next_catchpoint: u64,
}

pub enum Setting {
    Signal(Signal, crate::SignalPolicy),
    ExceptionStops(crate::ExceptionStops),
    ExecStops(bool),
    StepRuntime(crate::StepRuntime),
    StepSkips(crate::StepSkips),
    Views(Arc<crate::view::ViewSet>),
    ViewsEnabled(bool),
    AddCatchpoint(crate::Catchpoint),
    RemoveCatchpoint(crate::CatchpointId),
}

impl Following {
    pub(crate) fn new(policy: Policy, handovers: Option<Arc<dyn HandoverSink>>) -> Self {
        #[cfg(test)]
        let test_forks = handovers
            .is_none()
            .then(|| Arc::new(TestHandoverSink::default()));
        #[cfg(test)]
        let handovers = handovers.or_else(|| test_forks.as_ref().map(|sink| Arc::clone(sink) as _));
        Self {
            policy,
            handovers,
            #[cfg(test)]
            test_forks,
            settings: Mutex::new(Settings {
                next_catchpoint: 1,
                ..Settings::default()
            }),
        }
    }

    pub(crate) fn next_catchpoint(&self) -> crate::CatchpointId {
        let mut settings = self.settings();
        let id = crate::CatchpointId::new(settings.next_catchpoint);
        settings.next_catchpoint += 1;
        id
    }

    fn settings(&self) -> std::sync::MutexGuard<'_, Settings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn transfer(&self, transfer: Transfer) {
        if let Some(sink) = &self.handovers {
            sink.transfer(transfer);
        }
    }

    pub(crate) fn demote(
        &self,
        pid: ProcessId,
        parent: Option<ProcessId>,
        launched: bool,
        program: PathBuf,
    ) {
        if let Some(sink) = &self.handovers {
            sink.demote(pid, parent, launched, program);
        }
    }

    pub(crate) fn follows(&self) -> bool {
        self.policy.policy.mode != crate::FollowMode::None
    }

    pub(crate) fn debugs(&self, program: &Path) -> bool {
        let inode = std::fs::metadata(program)
            .ok()
            .map(|metadata| std::os::unix::fs::MetadataExt::ino(&metadata));
        self.policy.decide(program, inode) == Decision::Debug
    }

    #[cfg(test)]
    pub(crate) fn take_forks(&self) -> Vec<(ProcessId, ProcessId, bool)> {
        self.test_forks.as_ref().map_or_else(Vec::new, |sink| {
            std::mem::take(&mut *sink.0.lock().unwrap_or_else(PoisonError::into_inner))
        })
    }
}

pub struct Membership {
    pub(crate) following: Arc<Following>,
    pub(crate) root: bool,
    pub(crate) parent: Option<ProcessId>,
    pub(crate) settings_taken: u64,
}

pub fn share<P: TargetRead>(ctrl: &mut Controller<P>, setting: Setting) {
    let Some(membership) = ctrl.group.as_mut() else {
        return;
    };

    let mut settings = membership.following.settings();
    let changed = match setting {
        Setting::Signal(signal, policy) => settings.signals.insert(signal, policy) != Some(policy),
        Setting::ExceptionStops(stops) => {
            settings.exception_stops.replace(stops.clone()) != Some(stops)
        }
        Setting::ExecStops(stops) => settings.exec_stops.replace(stops) != Some(stops),
        Setting::StepRuntime(runtime) => settings.step_runtime.replace(runtime) != Some(runtime),
        Setting::StepSkips(skips) => settings.step_skips.replace(skips.clone()) != Some(skips),
        Setting::Views(views) => !settings
            .views
            .replace(Arc::clone(&views))
            .is_some_and(|old| Arc::ptr_eq(&old, &views)),
        Setting::ViewsEnabled(enabled) => settings.views_enabled.replace(enabled) != Some(enabled),
        Setting::AddCatchpoint(catchpoint) => {
            let id = catchpoint.id;
            settings
                .catchpoints
                .insert(
                    id,
                    Catchpoint {
                        hit_count: 0,
                        ..catchpoint
                    },
                )
                .is_none()
        }
        Setting::RemoveCatchpoint(id) => settings.catchpoints.remove(&id).is_some(),
    };
    if !changed {
        return;
    }

    let complete = membership.settings_taken == settings.revision;
    settings.revision += 1;
    if complete {
        membership.settings_taken = settings.revision;
    }
}

pub fn join_group<P: LiveTraceOps>(ctrl: &mut Controller<P>, membership: Membership) {
    ctrl.group = Some(membership);
}

pub fn take_group_settings<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(membership) = ctrl.group.as_mut() else {
        return;
    };
    let settings = {
        let settings = membership.following.settings();
        if settings.revision == membership.settings_taken {
            return;
        }
        settings.clone()
    };
    membership.settings_taken = settings.revision;

    for (&signal, &policy) in &settings.signals {
        ctrl.traps.signals.set(signal, policy);
    }
    if let Some(stops) = settings.exec_stops {
        ctrl.traps.exec_stops = stops;
    }
    if let Some(runtime) = settings.step_runtime {
        ctrl.steps.runtime = runtime;
    }
    if let Some(skips) = settings.step_skips {
        ctrl.steps.step_skips = skips;
    }
    if let Some(views) = settings.views
        && !Arc::ptr_eq(&views, &ctrl.views.set)
    {
        ctrl.views.replace(views);
    }
    if let Some(enabled) = settings.views_enabled {
        ctrl.views.enabled = enabled;
    }
    if let Some(stops) = settings.exception_stops
        && stops != ctrl.runtimes.exception_stops
    {
        crate::control::internal_stops::edit(
            ctrl,
            crate::control::Edit::SetExceptionStops {
                stops,
                reply: oneshot::channel().0,
            },
        );
    }

    let removed = ctrl
        .traps
        .catchpoints
        .keys()
        .filter(|id| !settings.catchpoints.contains_key(id))
        .copied()
        .collect::<Vec<_>>();
    for id in removed {
        crate::control::internal_stops::edit(
            ctrl,
            crate::control::Edit::RemoveCatchpoint {
                id,
                reply: oneshot::channel().0,
            },
        );
    }
    for (id, catchpoint) in settings.catchpoints {
        if !ctrl.traps.catchpoints.contains_key(&id) {
            crate::control::internal_stops::edit(
                ctrl,
                crate::control::Edit::AddCatchpoint {
                    id: Some(id),
                    calls: catchpoint.calls,
                    phase: catchpoint.phase,
                    condition: catchpoint.condition,
                    reply: oneshot::channel().0,
                },
            );
        }
    }
}

pub fn forked_program<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    child: ProcessId,
) -> Option<(Executable, DebugInfo)> {
    let main = ctrl.modules.loaded.get(&ctrl.modules.main.id)?;
    Some((
        Executable {
            display_path: Arc::clone(&ctrl.modules.main.executable),
            launch_path: Arc::clone(&ctrl.modules.main.executable),
            identity: ctrl.modules.main.identity,
            process_start_time: ctrl.ptrace.process_start_time(child),
            debug_files: ctrl.modules.debug_files.clone(),
            kept: None,
            c_library: ctrl.modules.main.c_library,
        },
        DebugInfo {
            image: Arc::clone(&ctrl.modules.main.image),
            unwind: Arc::clone(&ctrl.modules.main.unwind),
            variables: Arc::clone(&main.variables),
        },
    ))
}

pub fn following<P: LiveTraceOps>(ctrl: &Controller<P>) -> Option<&Arc<Following>> {
    ctrl.group.as_ref().map(|group| &group.following)
}

/// Whether this program is here to start the one that the user named, as Cargo is.
pub fn is_launcher<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.group.as_ref().is_some_and(|group| {
        let policy = &group.following.policy;
        group.root
            && !policy.policy.programs.is_empty()
            && !policy.names(&ctrl.modules.main.executable)
    })
}

pub fn demotes_at_exec<P: LiveTraceOps>(ctrl: &Controller<P>, program: &Path) -> bool {
    ctrl.group
        .as_ref()
        .is_some_and(|group| !group.root && !group.following.debugs(program))
        && ctrl.session.inferior().is_some_and(|inferior| {
            !(inferior.tracked.values()).any(|record| *record == crate::control::Tracked::Retired)
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Debug,
    Watch,
}

pub struct Policy {
    pub(crate) policy: FollowPolicy,
    pub(crate) launched: Option<u64>,
}

impl Policy {
    fn names(&self, program: &Path) -> bool {
        program
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                self.policy
                    .programs
                    .iter()
                    .any(|pattern| matches_glob(pattern, name))
            })
    }

    pub(crate) fn decide(&self, program: &Path, inode: Option<u64>) -> Decision {
        let named = self.names(program);
        let debug = match self.policy.mode {
            FollowMode::All => true,
            FollowMode::None => false,
            FollowMode::Auto => {
                named
                    || inode.is_some_and(|inode| self.launched == Some(inode))
                    || program_runtime(program).is_some()
            }
        };

        if debug {
            Decision::Debug
        } else {
            Decision::Watch
        }
    }
}

fn strtab_has_runtime_hint(strings: &[u8]) -> bool {
    memchr::memmem::find(strings, b"v8dbg_").is_some()
        || memchr::memmem::find(strings, b"_PyRuntime").is_some()
}

fn runtime_from_symbol_name(name: &[u8]) -> Option<&'static str> {
    let stripped = name.strip_prefix(b"_").unwrap_or(name);
    if name.starts_with(b"v8dbg_") || stripped.starts_with(b"v8dbg_") {
        Some("node")
    } else if name == b"_PyRuntime" || name == b"__PyRuntime" {
        Some("python")
    } else {
        None
    }
}

/// Scans an ELF `.dynsym`/`.symtab` section in memory against its paired string
/// table without triggering per-symbol `ReadCache` `lseek`+`read` syscalls.
fn scan_elf_symtab_in_memory(
    symtab: &[u8],
    strtab: &[u8],
    is_64: bool,
    little_endian: bool,
) -> Option<&'static str> {
    let entry_size = if is_64 { 24 } else { 16 };
    for entry in symtab.chunks_exact(entry_size) {
        let Some(&[b0, b1, b2, b3]) = entry.first_chunk::<4>() else {
            continue;
        };
        let st_name = if little_endian {
            u32::from_le_bytes([b0, b1, b2, b3])
        } else {
            u32::from_be_bytes([b0, b1, b2, b3])
        } as usize;
        if st_name == 0 {
            continue;
        }
        let Some(rest) = strtab.get(st_name..) else {
            continue;
        };
        let len = memchr::memchr(0, rest).unwrap_or(rest.len());
        if let Some(name) = rest.get(..len)
            && let Some(runtime) = runtime_from_symbol_name(name)
        {
            return Some(runtime);
        }
    }
    None
}

#[must_use]
pub fn program_runtime(program: &Path) -> Option<&'static str> {
    use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

    let file = std::fs::File::open(program).ok()?;
    let cache = object::read::ReadCache::new(file);
    let object = crate::debug_info::macho::parse_native_read_ref(&cache).ok()?;

    if object.section_by_name(".go.buildinfo").is_some()
        || object.section_by_name("__go_buildinfo").is_some()
    {
        return Some("go");
    }

    if matches!(object, object::File::MachO64(_) | object::File::MachO32(_)) {
        if let Ok(imports) = object.imports() {
            for import in imports {
                let lib = import.library();
                if memchr::memmem::find(lib, b"libnode").is_some() {
                    return Some("node");
                }
                if memchr::memmem::find(lib, b"libpython3.").is_some()
                    || memchr::memmem::find(lib, b"Python.framework").is_some()
                {
                    return Some("python");
                }
            }
        }
        for symbol in object.symbols() {
            if let Ok(name) = symbol.name_bytes()
                && let Some(runtime) = runtime_from_symbol_name(name)
            {
                return Some(runtime);
            }
        }
        return None;
    }

    let is_64 = object.is_64();
    let little_endian = object.is_little_endian();

    if let Some(strings) = object
        .section_by_name(".dynstr")
        .and_then(|section| section.data().ok())
    {
        let needs = |name: &[u8]| {
            strings
                .split(|byte| *byte == 0)
                .any(|entry| entry.starts_with(name))
        };
        if needs(b"libnode.so") {
            return Some("node");
        }
        if needs(b"libpython3.") {
            return Some("python");
        }
        if strtab_has_runtime_hint(strings) {
            if let Some(dynsym) = object
                .section_by_name(".dynsym")
                .and_then(|section| section.data().ok())
            {
                if let Some(runtime) =
                    scan_elf_symtab_in_memory(dynsym, strings, is_64, little_endian)
                {
                    return Some(runtime);
                }
            } else {
                for symbol in object.dynamic_symbols() {
                    if let Ok(name) = symbol.name_bytes()
                        && let Some(runtime) = runtime_from_symbol_name(name)
                    {
                        return Some(runtime);
                    }
                }
            }
        }
    }

    if let Some(strings) = object
        .section_by_name(".strtab")
        .and_then(|section| section.data().ok())
        && strtab_has_runtime_hint(strings)
    {
        if let Some(symtab) = object
            .section_by_name(".symtab")
            .and_then(|section| section.data().ok())
        {
            if let Some(runtime) = scan_elf_symtab_in_memory(symtab, strings, is_64, little_endian)
            {
                return Some(runtime);
            }
        } else {
            for symbol in object.symbols() {
                if let Ok(name) = symbol.name_bytes()
                    && let Some(runtime) = runtime_from_symbol_name(name)
                {
                    return Some(runtime);
                }
            }
        }
    }

    None
}

pub fn matches_glob(pattern: &str, name: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let name = name.chars().collect::<Vec<_>>();
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;

    while let Some(&current) = name.get(n) {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == current => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((star_p, star_n)) => {
                    p = star_p + 1;
                    n = star_n + 1;
                    star = Some((star_p, star_n + 1));
                }
                None => return false,
            },
        }
    }

    pattern
        .get(p..)
        .is_some_and(|rest| rest.iter().all(|c| *c == '*'))
}

#[derive(Debug, Clone, Copy)]
pub struct Capacity {
    pub requests: usize,
    pub events: usize,
}

pub enum GroupNotice {
    Joined(Joined),
    Watched {
        process: ProcessId,
        parent: Option<ProcessId>,
        program: PathBuf,
    },
    Unfollowed {
        process: ProcessId,
        program: PathBuf,
        reason: String,
    },
}

pub struct Joined {
    pub process: ProcessId,
    pub parent: Option<ProcessId>,
    pub executed: Option<PathBuf>,
    pub requests: mpsc::Sender<ControllerMessage>,
    pub events: broadcast::Sender<DebuggerEvent>,
    pub program: watch::Receiver<Arc<ModuleImage>>,
    pub launched: Arc<PathBuf>,
    pub controller: ControllerJoin,
    pub started: Started,
}

pub enum Started {
    Fork(oneshot::Receiver<Result<StopId>>),
    Exec(oneshot::Receiver<Result<ExecutionId>>),
}

impl Started {
    pub async fn wait(self) -> Result<()> {
        let cancelled = |_| crate::Error::RequestCancelled;
        match self {
            Self::Fork(started) => started.await.map_err(cancelled)?.map(drop),
            Self::Exec(started) => started.await.map_err(cancelled)?.map(drop),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_symtab_scan_matches_exact_runtime_symbols_only() {
        let make_sym64 = |st_name: u32| -> [u8; 24] {
            let mut entry = [0u8; 24];
            entry[..4].copy_from_slice(&st_name.to_le_bytes());
            entry
        };

        let strtab = b"\0not_v8dbg_x\0my_PyRuntime_helper\0";
        let mut symtab = Vec::new();
        symtab.extend_from_slice(&make_sym64(0));
        symtab.extend_from_slice(&make_sym64(1));
        symtab.extend_from_slice(&make_sym64(13));
        assert!(strtab_has_runtime_hint(strtab));
        assert_eq!(scan_elf_symtab_in_memory(&symtab, strtab, true, true), None);

        let py_strtab = b"\0foo\0_PyRuntime\0";
        let mut py_symtab = Vec::new();
        py_symtab.extend_from_slice(&make_sym64(1));
        py_symtab.extend_from_slice(&make_sym64(5));
        assert_eq!(
            scan_elf_symtab_in_memory(&py_symtab, py_strtab, true, true),
            Some("python")
        );

        let v8_strtab = b"\0v8dbg_class_String\0";
        let v8_symtab = make_sym64(1);
        assert_eq!(
            scan_elf_symtab_in_memory(&v8_symtab, v8_strtab, true, true),
            Some("node")
        );

        assert!(!strtab_has_runtime_hint(b"\0main\0printf\0"));
    }

    fn glob_reference(pattern: &[char], name: &[char]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some(('*', rest)) => (0..=name.len()).any(|taken| glob_reference(rest, &name[taken..])),
            Some((&first, rest)) => name.split_first().is_some_and(|(&character, name)| {
                (first == '?' || first == character) && glob_reference(rest, name)
            }),
        }
    }

    #[test]
    fn globs_match_as_the_reference_does_on_every_short_input() {
        fn words(alphabet: &[char], longest: usize) -> Vec<Vec<char>> {
            let mut words = vec![Vec::new()];
            let mut last = vec![Vec::new()];
            for _ in 0..longest {
                last = last
                    .iter()
                    .flat_map(|word: &Vec<char>| {
                        alphabet.iter().map(move |&character| {
                            let mut longer = word.clone();
                            longer.push(character);
                            longer
                        })
                    })
                    .collect();
                words.extend(last.iter().cloned());
            }
            words
        }

        let names = words(&['a', 'b'], 6);
        for pattern in words(&['a', 'b', '*', '?'], 5) {
            let text = pattern.iter().collect::<String>();
            for name in &names {
                assert_eq!(
                    matches_glob(&text, &name.iter().collect::<String>()),
                    glob_reference(&pattern, name),
                    "{text:?} against {name:?}"
                );
            }
        }
    }
}
