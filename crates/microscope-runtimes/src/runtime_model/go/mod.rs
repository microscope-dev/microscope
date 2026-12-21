//! Go runtime model for goroutines, stack switches, cgo boundaries, profiler
//! labels, interface dynamic types, and panic/fatal hooks.
//!
//! All struct offsets and status constants are resolved from DWARF at bind
//! time rather than hardcoded per Go release.

mod exceptions;
mod layout;
mod types;

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use layout::{GStatus, Goroutines, Labels, Layout, Missing, Threads};
pub use layout::{StackLayout as GoStackLayout, stack_layout as go_stack_layout};

use super::{
    CodeAddress, Crossing, DynamicValue, Partial, RuntimeException, RuntimeHook, RuntimeImage,
    RuntimeModel, RuntimeSignals, RuntimeStop, RuntimeTask, StartedTask, StoredValue, TaskContext,
    TaskLabels, TaskPage, TaskRef, TaskStarter, ThreadActivity, Unbound,
};

use microscope_debuginfo::unwind::aarch64;
use microscope_debuginfo::unwind::x86_64::{R12, RAX, RBP, RBX, RDI, RIP, RSI, RSP};
use microscope_debuginfo::unwind::{DwarfRegister, RegisterFile};

use microscope_core::{
    AddressRange, Architecture, ImageAddress, StackSegment, TargetOs, TaskState, ThreadId,
    VirtualAddress,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct GoArchRegs {
    pub pc: DwarfRegister,
    pub sp: DwarfRegister,
    pub fp: DwarfRegister,
    pub lr: Option<DwarfRegister>,
    pub arg0: DwarfRegister,
    pub arg1: DwarfRegister,
    pub arg0_name: &'static str,
    pub c_arg0: DwarfRegister,
    pub c_arg0_name: &'static str,
    pub sp_name: &'static str,
    pub vdso_saved_sp: (DwarfRegister, &'static str),
    pub clone_stack_arg: (DwarfRegister, &'static str),
}

impl GoArchRegs {
    pub(super) const fn for_arch(arch: Architecture) -> Self {
        match arch {
            Architecture::X86_64 => Self {
                pc: RIP,
                sp: RSP,
                fp: RBP,
                lr: None,
                arg0: RAX,
                arg1: RBX,
                arg0_name: "rax",
                c_arg0: RDI,
                c_arg0_name: "rdi",
                sp_name: "rsp",
                vdso_saved_sp: (R12, "r12"),
                clone_stack_arg: (RSI, "rsi"),
            },
            Architecture::Aarch64 => Self {
                pc: aarch64::PC,
                sp: aarch64::SP,
                fp: aarch64::FP,
                lr: Some(aarch64::LR),
                arg0: aarch64::X0,
                arg1: aarch64::X1,
                arg0_name: "x0",
                c_arg0: aarch64::X0,
                c_arg0_name: "x0",
                sp_name: "sp",
                vdso_saved_sp: (aarch64::X20, "x20"),
                clone_stack_arg: (aarch64::X1, "x1"),
            },
        }
    }
}

const VERIFIED: (u64, u64) = (1, 27);

pub(super) const TASK_NOUN: (&str, &str) = ("goroutine", "goroutines");

pub(super) use exceptions::EXCEPTION_FILTERS;

const LINUX_SIGURG: i32 = 23;
const LINUX_SIGBUS: i32 = 7;
const MACOS_SIGURG: i32 = 16;
const MACOS_SIGBUS: i32 = 10;
const SIGFPE: i32 = 8;
const SIGSEGV: i32 = 11;

/// Signals owned by the Go runtime: `SIGURG` drives async goroutine preemption
/// and can be deferred during stepping; `SIGBUS`, `SIGFPE`, and `SIGSEGV` are
/// caught by Go's signal handler to turn faults into panics.
const LINUX_SIGNALS: RuntimeSignals = RuntimeSignals {
    deferrable: &[LINUX_SIGURG],
    handled: &[LINUX_SIGBUS, SIGFPE, SIGSEGV],
};

const MACOS_SIGNALS: RuntimeSignals = RuntimeSignals {
    deferrable: &[MACOS_SIGURG],
    handled: &[MACOS_SIGBUS, SIGFPE, SIGSEGV],
};

const fn signals_for(os: TargetOs) -> RuntimeSignals {
    match os {
        TargetOs::Macos => MACOS_SIGNALS,
        TargetOs::Linux => LINUX_SIGNALS,
    }
}

const STRIPPED: &str = "the program has no debug information describing Go's runtime";

const OLDEST: (u64, u64) = (1, 20);

const MAX_GOROUTINES: u64 = 1 << 24;

const SCAN_PER_TASK: u64 = 4;
const MIN_SCAN: u64 = 256;

const MAX_LABELS: u64 = 64;

pub fn detect(
    image: Arc<dyn RuntimeImage + Send + Sync>,
) -> Option<Result<Arc<dyn RuntimeModel>, Unbound>> {
    let signals = signals_for(image.target().os);
    let Some(version) = image
        .producers()
        .iter()
        .find_map(|producer| version(producer))
    else {
        return image.has_function("runtime.goexit").then(|| {
            Err(Unbound {
                reason: STRIPPED.into(),
                deferrable: signals.deferrable,
            })
        });
    };

    Some(
        GoRuntime::bind(image, version)
            .map(|model| Arc::new(model) as Arc<dyn RuntimeModel>)
            .map_err(|reason| Unbound {
                reason,
                deferrable: signals.deferrable,
            }),
    )
}

fn version(producer: &str) -> Option<(u64, u64, Arc<str>)> {
    let release = producer.strip_prefix("Go cmd/compile go")?;
    let release = release.split([';', ' ']).next()?;
    let mut parts = release.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|character: char| !character.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor, format!("go{release}").into()))
}

#[derive(Debug)]
struct GoRuntime {
    image: Arc<dyn RuntimeImage + Send + Sync>,
    layout: Layout,

    unverified: Option<Arc<str>>,

    starting: Vec<AddressRange<ImageAddress>>,

    internal: Internal,

    names: OnceLock<Names>,

    hooks: exceptions::Hooks,
    exceptions: Result<exceptions::Layout, Missing>,

    interfaces: Result<types::Interfaces, Missing>,

    copystack: Option<ImageAddress>,

    newproc1: Option<ImageAddress>,

    call_outs: Vec<(ImageAddress, DwarfRegister, &'static str)>,
}

impl GoRuntime {
    fn bind(
        image: Arc<dyn RuntimeImage + Send + Sync>,
        (major, minor, release): (u64, u64, Arc<str>),
    ) -> Result<Self, Arc<str>> {
        if (major, minor) < OLDEST {
            return Err(format!("{release}'s runtime is too old to read").into());
        }

        let unverified = ((major, minor) != VERIFIED).then(|| {
            format!(
                "{release} is unverified; its runtime is read as go{}.{}'s",
                VERIFIED.0, VERIFIED.1
            )
            .into()
        });

        let code = |name: &str| {
            let symbol = image
                .symbol(name)
                .or_else(|| image.symbol(&format!("{name}.abi0")))?;
            Some(AddressRange {
                start: symbol.address,
                end: ImageAddress::new(symbol.address.get().checked_add(symbol.size?)?),
            })
        };

        let starting = code("runtime.settls").into_iter().collect();
        let regs = GoArchRegs::for_arch(image.target().architecture);

        Ok(Self {
            layout: Layout::bind(image.as_ref()),
            internal: Internal::bind(image.as_ref()),
            hooks: exceptions::Hooks::bind(image.as_ref()),
            exceptions: exceptions::Layout::bind(image.as_ref()),
            interfaces: types::Interfaces::bind(image.as_ref()),
            copystack: layout::symbol(image.as_ref(), "runtime.copystack").ok(),
            newproc1: layout::symbol(image.as_ref(), "runtime.newproc1").ok(),
            call_outs: [
                ("runtime.cgocall", regs.arg0, regs.arg0_name),
                ("crosscall2", regs.c_arg0, regs.c_arg0_name),
            ]
            .into_iter()
            .filter_map(|(name, register, register_name)| {
                Some((code(name)?.start, register, register_name))
            })
            .collect(),
            image,
            unverified,
            starting,
            names: OnceLock::new(),
        })
    }

    fn partial<T>(&self, value: T) -> Partial<T> {
        Partial {
            value,
            gaps: self.unverified.iter().cloned().collect(),
        }
    }

    fn goroutines(&self) -> Result<&Goroutines, Missing> {
        self.layout.goroutines.as_ref().map_err(Arc::clone)
    }

    fn threads(&self) -> Result<&Threads, Missing> {
        self.layout.threads.as_ref().map_err(Arc::clone)
    }

    fn allgs(&self, stop: &dyn RuntimeStop) -> Result<Vec<u64>, Arc<str>> {
        self.allgs_from(stop, 0, MAX_GOROUTINES)
    }

    fn allgs_from(
        &self,
        stop: &dyn RuntimeStop,
        start: u64,
        count: u64,
    ) -> Result<Vec<u64>, Arc<str>> {
        let layout = self.goroutines()?;
        let bias = stop.load_bias();
        let at = |address: ImageAddress| bias.wrapping_load(address);
        let length = word(stop, at(layout.allglen)).ok_or("runtime.allglen is unreadable")?;
        let array = word(stop, at(layout.allgs)).ok_or("runtime.allgs is unreadable")?;
        let capacity = word(
            stop,
            VirtualAddress::new(at(layout.allgs).get().wrapping_add(8)),
        )
        .ok_or("runtime.allgs is unreadable")?;
        if length > capacity || length > MAX_GOROUTINES {
            return Err(
                format!("runtime.allglen is {length}, beyond what runtime.allgs holds").into(),
            );
        }

        let end = start.saturating_add(count).min(length);
        let Some(read) = end.checked_sub(start).filter(|read| *read > 0) else {
            return Ok(Vec::new());
        };

        let mut bytes = vec![0; usize::try_from(read * 8).map_err(|_| "allgs is too large")?];
        if !stop.read(
            VirtualAddress::new(array.wrapping_add(start * 8)),
            &mut bytes,
        ) {
            return Err(format!("runtime.allgs at {array:#x} is unreadable").into());
        }

        Ok(bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_le_bytes(*chunk))
            .collect())
    }

    fn goroutine<'a>(
        &'a self,
        stop: &'a dyn RuntimeStop,
        names: &Names,
        m_threads: &OnceCell<MThreads<'a>>,
        g: u64,
    ) -> Result<Option<RuntimeTask>, Arc<str>> {
        let layout = self.goroutines()?;
        let unreadable = || Arc::<str>::from(format!("goroutine at {g:#x} is unreadable"));
        let field = |offset: u64, size: usize| {
            read_unsigned(stop, VirtualAddress::new(g.wrapping_add(offset)), size)
                .ok_or_else(unreadable)
        };

        let word = |offset| field(offset, 8);
        let status = field(layout.status, 4)?;
        let class = layout.statuses.classify(status);
        let state = match class {
            GStatus::Dead => return Ok(None),
            GStatus::OnThread => TaskState::Running,
            GStatus::Runnable => TaskState::Runnable,
            GStatus::Waiting | GStatus::Blocked => TaskState::Blocked,
            GStatus::Idle => TaskState::Unknown("the goroutine is being created".into()),
            GStatus::Unknown => {
                TaskState::Unknown(format!("the goroutine's status {status:#x} is unknown").into())
            }
        };

        let number = word(layout.goid)?;

        let m = word(layout.m)?;
        let thread = if m == 0 {
            None
        } else {
            let m_word = |offset: u64| {
                read_unsigned(stop, VirtualAddress::new(m.wrapping_add(offset)), 8).ok_or_else(
                    || Arc::<str>::from(format!("the thread of goroutine {number} is unreadable")),
                )
            };

            let procid = m_word(layout.m_procid)?;
            if procid != 0 && m_word(layout.m_curg)? == g {
                m_threads
                    .get_or_init(|| MThreads::new(self, stop))
                    .resolve(m, procid)
            } else {
                None
            }
        };

        let base = status & !layout.statuses.scan;
        let wait_reason = field(layout.wait_reason, 1)?;
        let detail = if class == GStatus::Waiting && wait_reason != 0 {
            names
                .wait_reasons
                .get(usize::try_from(wait_reason).unwrap_or(usize::MAX))
                .cloned()
                .flatten()
        } else {
            names
                .statuses
                .get(usize::try_from(base).unwrap_or(usize::MAX))
                .cloned()
                .flatten()
        };

        let address = |value: u64| (value != 0).then(|| VirtualAddress::new(value));
        let on_thread = class == GStatus::OnThread;
        let entry = word(layout.startpc)?;

        let resume = word(layout.sched_pc)?;
        let resume = address(resume).map(|address| CodeAddress {
            address,
            after_call: resume != entry,
        });

        let creation = address(word(layout.gopc)?)
            .filter(|_| number != 1)
            .map(|address| CodeAddress {
                address,
                after_call: true,
            });

        Ok(Some(RuntimeTask {
            number,
            locator: g,
            state,
            detail,
            thread,
            resume: if on_thread { None } else { resume },
            creation,
            spawned: None,
            entry: address(entry),
            parent: layout
                .parent_goid
                .map(word)
                .transpose()?
                .filter(|parent| *parent != 0),
            internal: self.internal.is_internal(
                self.image.as_ref(),
                stop.load_bias().wrapping_unload(VirtualAddress::new(entry)),
            ),
            labels: Vec::new(),
            callback: None,
            stackless: false,
        }))
    }

    fn page(
        &self,
        stop: &dyn RuntimeStop,
        start: u64,
        limit: usize,
        program_only: bool,
        least: u64,
    ) -> Partial<TaskPage> {
        let mut page = self.partial(TaskPage {
            tasks: Vec::new(),
            next: None,
        });
        let scanned = u64::try_from(limit)
            .unwrap_or(u64::MAX)
            .saturating_mul(SCAN_PER_TASK)
            .max(least);

        let allgs = match self.allgs_from(stop, start, scanned.saturating_add(1)) {
            Ok(allgs) => allgs,
            Err(reason) => {
                page.gaps.push(reason);
                return page;
            }
        };

        let names = self.names(stop);
        let m_threads = OnceCell::new();

        let labels = self.layout.labels.as_ref();
        if let Err(reason) = labels {
            page.gaps
                .push(format!("profiler labels are not read: {reason}").into());
        }

        for (index, &g) in (start..).zip(&allgs) {
            if page.value.tasks.len() == limit || index - start == scanned {
                page.value.next = Some(index);
                break;
            }

            match self.goroutine(stop, names, &m_threads, g) {
                Ok(Some(task)) if program_only && task.internal => {}
                Ok(Some(mut task)) => {
                    if let Ok(layout) = labels {
                        match read_labels(stop, layout, g) {
                            Ok(read) => task.labels = read,
                            Err(reason) => page.gaps.push(
                                format!("goroutine {}'s labels: {reason}", task.number).into(),
                            ),
                        }
                    }

                    page.value.tasks.push(task);
                }
                Ok(None) => {}
                Err(reason) => page.gaps.push(reason),
            }
        }

        page
    }

    fn names(&self, stop: &dyn RuntimeStop) -> &Names {
        self.names.get_or_init(|| Names::read(self, stop))
    }
}

impl RuntimeModel for GoRuntime {
    fn signals(&self) -> RuntimeSignals {
        signals_for(self.image.target().os)
    }

    fn hooks(&self) -> &[RuntimeHook] {
        self.hooks.all()
    }

    fn exception(
        &self,
        stop: &dyn RuntimeStop,
        hook: ImageAddress,
        registers: &RegisterFile,
    ) -> Result<RuntimeException, Arc<str>> {
        let regs = GoArchRegs::for_arch(self.image.target().architecture);
        exceptions::exception(&self.hooks, &self.exceptions, regs, stop, hook, registers)
    }

    fn dynamic_value(
        &self,
        stop: &dyn RuntimeStop,
        representation: &str,
        value: StoredValue<'_>,
    ) -> Option<Result<DynamicValue, Arc<str>>> {
        match &self.interfaces {
            Ok(interfaces) => interfaces.value(stop, representation, value),
            Err(missing) => Some(Err(Arc::clone(missing))),
        }
    }

    fn task_runtime(&self) -> Option<&dyn super::TaskRuntime> {
        Some(self)
    }

    fn stack_switching(&self) -> Option<&dyn super::StackSwitchingRuntime> {
        Some(self)
    }
}

impl super::TaskRuntime for GoRuntime {
    fn task_noun(&self) -> &'static str {
        TASK_NOUN.0
    }

    fn tasks(
        &self,
        stop: &dyn RuntimeStop,
        start: u64,
        limit: usize,
        program_only: bool,
    ) -> Partial<TaskPage> {
        let _span = crate::span!("go tasks");
        self.page(stop, start, limit, program_only, MIN_SCAN)
    }

    fn thread_activity(&self, stop: &dyn RuntimeStop, thread: ThreadId) -> ThreadActivity {
        match self.activity(stop, thread) {
            Ok(activity) => activity,
            Err(reason) => ThreadActivity::Unknown(reason),
        }
    }

    fn task_context(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<TaskContext>, Arc<str>> {
        let layout = self.goroutines()?;
        let number = task.number;
        let Some((g, task)) = self.find(stop, task)? else {
            return Ok(None);
        };

        if task.state == TaskState::Running {
            return task
                .thread
                .map(|thread| Some(TaskContext::OnThread(thread)))
                .ok_or_else(|| format!("the thread running goroutine {number} is unknown").into());
        }

        let word = |offset: u64| {
            read_unsigned(stop, VirtualAddress::new(g.wrapping_add(offset)), 8).ok_or_else(|| {
                Arc::<str>::from(format!(
                    "goroutine {number}'s saved registers are unreadable"
                ))
            })
        };

        let (pc, sp, bp) = (
            word(layout.sched_pc)?,
            word(layout.sched_sp)?,
            word(layout.sched_bp)?,
        );
        if pc == 0 || sp == 0 {
            return Err(format!("goroutine {number} has no saved registers").into());
        }

        let stack = self.stack(stop, g)?;
        if !stack.contains(&sp) {
            return Err(format!(
                "goroutine {number}'s saved stack pointer {sp:#x} is outside its stack \
                 {:#x}..{:#x}",
                stack.start, stack.end
            )
            .into());
        }

        let regs = GoArchRegs::for_arch(self.image.target().architecture);
        let mut registers = RegisterFile::new([(regs.pc, pc), (regs.sp, sp)]);

        if bp != 0 {
            registers.set(regs.fp, bp);
        }
        if let (Some(lr_reg), Some(lr_off)) = (regs.lr, layout.sched_lr)
            && let Ok(lr) = word(lr_off)
            && lr != 0
        {
            registers.set(lr_reg, lr);
        }

        Ok(Some(TaskContext::Saved {
            registers: Box::new(registers),
            after_call: task.resume.is_none_or(|resume| resume.after_call),
        }))
    }

    fn task_starters(&self) -> Vec<TaskStarter> {
        self.newproc1
            .map(|entry| TaskStarter {
                entry,
                names_at_entry: false,
            })
            .into_iter()
            .collect()
    }

    fn started_task(
        &self,
        stop: &dyn RuntimeStop,
        _starter: ImageAddress,
        registers: &RegisterFile,
    ) -> Result<Option<StartedTask>, Arc<str>> {
        let regs = GoArchRegs::for_arch(self.image.target().architecture);
        let g = registers
            .get(regs.arg0)
            .ok_or("the goroutine newproc1 returns is unavailable")?;
        if !self.allgs(stop)?.contains(&g) {
            return Err(format!("newproc1 returns {g:#x}, which is no goroutine").into());
        }

        let names = self.names(stop);
        self.goroutine(stop, names, &OnceCell::new(), g)?
            .map(|task| {
                Some(StartedTask {
                    task,
                    coroutine: None,
                })
            })
            .ok_or_else(|| format!("newproc1 returns {g:#x}, which is dead").into())
    }
}

impl super::StackSwitchingRuntime for GoRuntime {
    fn thread_stacks(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
    ) -> Result<Vec<(std::ops::Range<u64>, StackSegment)>, Arc<str>> {
        let Some(gs) = self.thread_gs(stop, thread)? else {
            return Ok(Vec::new());
        };

        let mut stacks = Vec::new();
        for (g, segment) in [
            (gs.curg, StackSegment::Task),
            (gs.g0, StackSegment::System),
            (gs.gsignal, StackSegment::Signal),
        ] {
            if g == 0 {
                continue;
            }

            let stack = self.stack(stop, g)?;
            if !stack.is_empty() {
                stacks.push((stack, segment));
            }
        }

        Ok(stacks)
    }

    fn stack_mover(&self) -> Option<ImageAddress> {
        self.copystack
    }

    fn moving_task(
        &self,
        stop: &dyn RuntimeStop,
        registers: &RegisterFile,
    ) -> Result<u64, Arc<str>> {
        let regs = GoArchRegs::for_arch(self.image.target().architecture);
        let g = registers
            .get(regs.arg0)
            .ok_or("the goroutine copystack moves is unavailable")?;
        if !self.allgs(stop)?.contains(&g) {
            return Err(format!("copystack moves {g:#x}, which is no goroutine").into());
        }

        let names = self.names(stop);
        self.goroutine(stop, names, &OnceCell::new(), g)?
            .map(|task| task.number)
            .ok_or_else(|| format!("copystack moves {g:#x}, which runs no goroutine").into())
    }

    fn call_out(
        &self,
        entry: ImageAddress,
        registers: &RegisterFile,
    ) -> Option<Result<VirtualAddress, Arc<str>>> {
        let (_, register, name) = self
            .call_outs
            .iter()
            .find(|(address, ..)| *address == entry)?;
        Some(
            registers
                .get(*register)
                .map(VirtualAddress::new)
                .ok_or_else(|| format!("the function cgo calls, in {name}, is unknown").into()),
        )
    }

    fn retries_prologue(&self, entry: ImageAddress) -> bool {
        self.image.function_name(entry).is_some_and(|name| {
            matches!(
                name.strip_suffix(".abi0").unwrap_or(&name),
                "runtime.morestack" | "runtime.morestack_noctxt"
            )
        })
    }

    fn task_stack(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<std::ops::Range<u64>>, Arc<str>> {
        self.find(stop, task)?
            .map(|(g, _)| self.stack(stop, g))
            .transpose()
    }

    /// Follows Go stack switches (`systemstack`, `morestack`, `mcall`, `gogo`,
    /// `cgo`, and `vDSO` calls) back onto the caller's stack during unwinding.
    ///
    /// Returns [`Crossing::Stay`] when the unwinder is already on the target
    /// side of the transition, and [`Crossing::Outermost`] at `runtime.clone`'s
    /// child stack boundary or when no user goroutine (`curg`) is bound.
    #[expect(
        clippy::too_many_lines,
        reason = "handles all Go runtime stack-switch crossings in one dispatch table"
    )]
    fn cross(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: &RegisterFile,
        after_call: bool,
    ) -> Result<Crossing, Arc<str>> {
        let regs = GoArchRegs::for_arch(self.image.target().architecture);
        let pc = frame
            .get(regs.pc)
            .ok_or("the frame's instruction is unknown")?;
        let name = self
            .image
            .function_name(stop.load_bias().wrapping_unload(VirtualAddress::new(pc)));
        let register = |number: DwarfRegister, name: &str| {
            frame
                .get(number)
                .ok_or_else(|| Arc::<str>::from(format!("the frame's {name} is unknown")))
        };

        let switch = match name.as_deref() {
            Some("runtime.systemstack") => Switch::Returns,
            Some("runtime.asmcgocall") => {
                return self.cross_cgo_call(stop, thread, frame, after_call);
            }
            Some("runtime.cgocallback") => return self.cross_callback(stop, thread, frame),
            Some("runtime.morestack" | "runtime.mcall") => Switch::Abandons,
            // Go's vDSO wrappers switch to `g0` and stash the goroutine's `RSP`
            // in `R12` while setting `m.vdsoSP` non-zero.
            Some("runtime.nanotime1" | "runtime.vgetrandom1") => {
                let (saved_reg, saved_name) = regs.vdso_saved_sp;
                let saved_sp = register(saved_reg, saved_name)?;
                let gs = self
                    .thread_gs(stop, thread)?
                    .ok_or("the thread runs no goroutine")?;
                let vdso_sp = word(
                    stop,
                    VirtualAddress::new(gs.m.wrapping_add(self.threads()?.m_vdso_sp)),
                )
                .ok_or("the thread's m is unreadable")?;

                if vdso_sp == 0 || !self.stack(stop, gs.g)?.contains(&saved_sp) {
                    return Ok(Crossing::Stay);
                }

                let mut registers = frame.clone();
                registers.set(regs.sp, saved_sp);
                return Ok(Crossing::Resume(registers));
            }

            Some("runtime.clone") => {
                let (stk_reg, stk_name) = regs.clone_stack_arg;
                return Ok(
                    if register(regs.sp, regs.sp_name)? == register(stk_reg, stk_name)? {
                        Crossing::Outermost
                    } else {
                        Crossing::Stay
                    },
                );
            }
            Some("gogo") => Switch::Resumes,
            name => {
                return Err(format!(
                    "{} switches stacks in a way the debugger does not follow",
                    name.unwrap_or("the function")
                )
                .into());
            }
        };

        let layout = self.goroutines()?;
        let gs = self
            .thread_gs(stop, thread)?
            .ok_or("the thread runs no goroutine")?;

        let on_system = self
            .stack(stop, gs.g0)?
            .contains(&register(regs.sp, regs.sp_name)?);

        match switch {
            Switch::Resumes if on_system => return Ok(Crossing::Stay),
            Switch::Resumes => return Err("the thread is switching to a goroutine".into()),
            Switch::Returns | Switch::Abandons if !on_system => return Ok(Crossing::Stay),
            Switch::Returns | Switch::Abandons => {}
        }

        if gs.curg == 0 {
            return Ok(Crossing::Outermost);
        }

        self.listed(stop, gs.curg)?;
        let read = |offset: u64| {
            word(stop, VirtualAddress::new(gs.curg.wrapping_add(offset))).ok_or_else(|| {
                Arc::<str>::from(format!("the goroutine at {:#x} is unreadable", gs.curg))
            })
        };

        if read(layout.m)? != gs.m {
            return Err("the thread's goroutine is running on another thread".into());
        }

        let (saved_pc, sp, bp) = (
            read(layout.sched_pc)?,
            read(layout.sched_sp)?,
            read(layout.sched_bp)?,
        );
        if sp == 0 {
            return Err("the thread's goroutine saved no registers when it switched".into());
        }

        let mut registers = RegisterFile::new([(regs.sp, sp)]);
        if bp != 0 {
            registers.set(regs.fp, bp);
        }
        if let (Some(lr_reg), Some(lr_off)) = (regs.lr, layout.sched_lr)
            && let Ok(lr) = read(lr_off)
            && lr != 0
        {
            registers.set(lr_reg, lr);
        }

        Ok(match switch {
            Switch::Returns => {
                registers.set(regs.pc, pc);
                Crossing::Resume(registers)
            }
            Switch::Abandons | Switch::Resumes if saved_pc == 0 => {
                return Err("the thread's goroutine saved no instruction".into());
            }
            Switch::Abandons | Switch::Resumes => {
                registers.set(regs.pc, saved_pc);
                Crossing::Continue(registers)
            }
        })
    }
}

impl GoRuntime {
    /// Crosses from `g0` back to the calling goroutine stack inside
    /// `runtime.asmcgocall`.
    ///
    /// Go stores the goroutine's saved `RSP` as an offset from `stack.hi` (not
    /// a raw address) so it remains valid if `copystack` relocates the stack.
    fn cross_cgo_call(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: &RegisterFile,
        after_call: bool,
    ) -> Result<Crossing, Arc<str>> {
        let regs = GoArchRegs::for_arch(self.image.target().architecture);
        let sp = frame.get(regs.sp).ok_or("the frame's sp is unknown")?;
        let gs = self
            .thread_gs(stop, thread)?
            .ok_or("the thread runs no goroutine")?;
        if !self.stack(stop, gs.g0)?.contains(&sp) {
            return Ok(Crossing::Stay);
        }

        if !after_call {
            return Err("asmcgocall is between a goroutine's stack and the system stack".into());
        }

        let read = |address: u64, what: &str| {
            word(stop, VirtualAddress::new(address))
                .ok_or_else(|| Arc::<str>::from(format!("asmcgocall's {what} is unreadable")))
        };

        let (g_off, saved_off) = match self.image.target().architecture {
            Architecture::X86_64 => (8, 0),
            Architecture::Aarch64 => (0, 8),
        };
        let g = read(sp.wrapping_add(g_off), "goroutine")?;
        let saved = read(sp.wrapping_add(saved_off), "saved stack pointer")?;
        let caller = if g == 0 {
            saved
        } else {
            self.listed(stop, g)?;
            let stack = self.stack(stop, g)?;
            stack
                .end
                .checked_sub(saved)
                .filter(|caller| stack.contains(caller))
                .ok_or_else(|| {
                    format!("asmcgocall's goroutine {g:#x} was {saved:#x} deep in no stack it has")
                })?
        };

        let mut registers = frame.clone();
        registers.set(regs.sp, caller);
        Ok(Crossing::Resume(registers))
    }

    fn cross_callback(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: &RegisterFile,
    ) -> Result<Crossing, Arc<str>> {
        let regs = GoArchRegs::for_arch(self.image.target().architecture);
        let sp = frame.get(regs.sp).ok_or("the frame's sp is unknown")?;
        let gs = self
            .thread_gs(stop, thread)?
            .ok_or("the thread runs no goroutine")?;
        let system = self.stack(stop, gs.g0)?;
        if system.contains(&sp) {
            return Ok(Crossing::Stay);
        }

        let layout = self.goroutines()?;
        let saved = word(
            stop,
            VirtualAddress::new(gs.g0.wrapping_add(layout.sched_sp)),
        )
        .ok_or("the system stack's saved stack pointer is unreadable")?;
        if !system.contains(&saved) {
            return Err(
                format!("cgocallback's frame at {saved:#x} is not on the system stack").into(),
            );
        }

        let mut registers = frame.clone();
        registers.set(regs.sp, saved);
        Ok(Crossing::Resume(registers))
    }
}

/// How a Go runtime assembly trampoline transitions between stacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Switch {
    /// Returns to the caller on the original stack (`runtime.systemstack`).
    Returns,

    /// Never returns to the system stack; resumes the goroutine at `g.sched`
    /// (`runtime.morestack`, `runtime.mcall`).
    Abandons,

    /// Switches from `g0` into a goroutine (`gogo`).
    Resumes,
}

#[derive(Debug, Clone, Copy)]
struct ThreadGs {
    g: u64,
    m: u64,
    g0: u64,
    gsignal: u64,
    curg: u64,
}

/// Maps `runtime.m` addresses (and `m.procid` target thread IDs) to debugger
/// host [`ThreadId`]s at a stop.
///
/// Go writes OS-specific values into `m.procid` (`gettid()` in the target's
/// PID namespace on Linux, `pthread_self()` pointer on Darwin, Win32 thread ID
/// on Windows), whereas debugger [`ThreadId`]s are host thread identifiers
/// (e.g. Mach `THREAD_IDENTIFIER_INFO.thread_id` on macOS or outer-namespace
/// TID on Linux). Matching `g.m` against each stopped host thread's TLS `g.m`
/// resolves the exact host thread across every OS, falling back to
/// [`super::thread_ids::ThreadIds`] when TLS is unavailable.
struct MThreads<'a> {
    runtime: &'a GoRuntime,
    stop: &'a dyn RuntimeStop,
    threads: Vec<ThreadId>,
    by_target_tid: Option<super::thread_ids::ThreadIds>,
    by_m: OnceCell<BTreeMap<u64, Option<ThreadId>>>,
}

impl<'a> MThreads<'a> {
    fn new(runtime: &'a GoRuntime, stop: &'a dyn RuntimeStop) -> Self {
        let threads = stop.threads();
        let by_target_tid = (!threads.is_empty())
            .then(|| super::thread_ids::ThreadIds::new(stop).ok())
            .flatten();
        Self {
            runtime,
            stop,
            threads,
            by_target_tid,
            by_m: OnceCell::new(),
        }
    }

    fn by_m(&self) -> &BTreeMap<u64, Option<ThreadId>> {
        self.by_m.get_or_init(|| {
            let mut map = BTreeMap::new();
            for &host_tid in &self.threads {
                if let Ok(Some(gs)) = self.runtime.thread_gs(self.stop, host_tid) {
                    map.entry(gs.m)
                        .and_modify(|known| {
                            if *known != Some(host_tid) {
                                *known = None;
                            }
                        })
                        .or_insert(Some(host_tid));
                }
            }
            map
        })
    }

    fn resolve(&self, m: u64, procid: u64) -> Option<ThreadId> {
        if self.threads.is_empty() {
            return Some(ThreadId::new(procid));
        }
        if let Some(ref ids) = self.by_target_tid {
            if let Ok(host_tid) = ids.lookup(procid) {
                return Some(host_tid);
            }
        } else {
            let candidate = ThreadId::new(procid);
            if self.threads.contains(&candidate) {
                return Some(candidate);
            }
        }
        self.by_m().get(&m).copied().flatten()
    }
}

impl GoRuntime {
    fn find(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<(u64, RuntimeTask)>, Arc<str>> {
        let layout = self.goroutines()?;
        let names = self.names(stop);
        let m_threads = OnceCell::new();
        let number = task.number;
        let numbered = |g: u64| word(stop, VirtualAddress::new(g.wrapping_add(layout.goid)));
        if let Some(g) = task.locator
            && numbered(g) == Some(number)
            && let Ok(Some(found)) = self.goroutine(stop, names, &m_threads, g)
        {
            return Ok(Some((g, found)));
        }

        let mut unreadable = None;

        for g in self.allgs(stop)? {
            match numbered(g) {
                Some(found) if found == number => {
                    match self.goroutine(stop, names, &m_threads, g) {
                        Ok(Some(task)) => return Ok(Some((g, task))),
                        Ok(None) => {}
                        Err(reason) => unreadable = unreadable.or(Some(reason)),
                    }
                }
                Some(_) => {}
                None => {
                    unreadable = unreadable
                        .or_else(|| Some(format!("the g at {g:#x} is unreadable").into()));
                }
            }
        }

        unreadable.map_or(Ok(None), |reason| {
            Err(format!("goroutine {number} was not found, and {reason}").into())
        })
    }

    fn activity(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
    ) -> Result<ThreadActivity, Arc<str>> {
        let layout = self.goroutines()?;
        let Some(gs) = self.thread_gs(stop, thread)? else {
            return Ok(ThreadActivity::Idle);
        };

        let (task, stack) = if gs.g == gs.g0 {
            (gs.curg, StackSegment::System)
        } else if gs.g == gs.gsignal {
            (gs.curg, StackSegment::Signal)
        } else {
            (gs.g, StackSegment::Task)
        };

        if task == 0 {
            return Ok(ThreadActivity::Idle);
        }

        self.listed(stop, task)?;
        let number = word(stop, VirtualAddress::new(task.wrapping_add(layout.goid)))
            .ok_or_else(|| format!("the thread's goroutine at {task:#x} is unreadable"))?;

        Ok(ThreadActivity::Task { number, stack })
    }

    fn thread_gs(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
    ) -> Result<Option<ThreadGs>, Arc<str>> {
        let threads = self.threads()?;
        if let Some(instruction) = stop.instruction(thread) {
            let image = stop.load_bias().wrapping_unload(instruction);
            if self.starting.iter().any(|range| range.contains(image)) {
                return Err("the thread is starting, before its goroutine is set".into());
            }
        }

        let slot = stop.thread_local_address(thread, threads.tls_g)?;
        let g = word(stop, slot).ok_or("the thread's goroutine is unreadable")?;
        if g == 0 {
            return Ok(None);
        }

        let read = |address: u64| {
            word(stop, VirtualAddress::new(address)).ok_or_else(|| {
                Arc::<str>::from(format!("the thread's goroutine at {g:#x} is unreadable"))
            })
        };

        let m = read(g.wrapping_add(threads.g_m))?;
        if m == 0 {
            return Err(format!("the thread's goroutine at {g:#x} has no m").into());
        }

        Ok(Some(ThreadGs {
            g,
            m,
            g0: read(m.wrapping_add(threads.m_g0))?,
            gsignal: read(m.wrapping_add(threads.m_gsignal))?,
            curg: read(m.wrapping_add(threads.m_curg))?,
        }))
    }

    fn stack(&self, stop: &dyn RuntimeStop, g: u64) -> Result<std::ops::Range<u64>, Arc<str>> {
        let threads = self.threads()?;
        let read = |offset: u64| word(stop, VirtualAddress::new(g.wrapping_add(offset)));
        read(threads.g_stack_lo)
            .zip(read(threads.g_stack_hi))
            .map(|(lo, hi)| lo..hi)
            .ok_or_else(|| format!("the stack bounds of the g at {g:#x} are unreadable").into())
    }

    fn listed(&self, stop: &dyn RuntimeStop, g: u64) -> Result<(), Arc<str>> {
        if self.allgs(stop)?.contains(&g) {
            Ok(())
        } else {
            Err(format!("the thread's goroutine at {g:#x} is not in runtime.allgs").into())
        }
    }
}

/// Distinguishes Go runtime-internal goroutines from user program goroutines.
///
/// Entries in `runtime.*` are treated as internal except known user entry
/// points (`runtime.main`, `runtime.corostart`, `runtime.handleAsyncEvent`).
#[derive(Debug, Default)]
struct Internal {
    program: Vec<ImageAddress>,
}

impl Internal {
    fn bind(image: &dyn RuntimeImage) -> Self {
        Self {
            program: [
                "runtime.main",
                "runtime.corostart",
                "runtime.handleAsyncEvent",
            ]
            .into_iter()
            .filter_map(|name| image.symbol(name).map(|symbol| symbol.address))
            .collect(),
        }
    }

    fn is_internal(&self, image: &dyn RuntimeImage, entry: ImageAddress) -> bool {
        !self.program.contains(&entry)
            && image
                .function_name(entry)
                .is_some_and(|name| name.starts_with("runtime."))
    }
}

#[derive(Debug, Default)]
struct Names {
    statuses: Vec<Option<Arc<str>>>,
    wait_reasons: Vec<Option<Arc<str>>>,
}

impl Names {
    fn read(runtime: &GoRuntime, stop: &dyn RuntimeStop) -> Self {
        let strings = |name: &str| {
            let Some(symbol) = runtime.image.symbol(name) else {
                return Vec::new();
            };

            let Some(count) = symbol.size.map(|size| size / 16) else {
                return Vec::new();
            };

            let base = stop.load_bias().wrapping_load(symbol.address).get();
            (0..count.min(256))
                .map(|index| string(stop, VirtualAddress::new(base.wrapping_add(index * 16))))
                .collect()
        };

        Self {
            statuses: strings("runtime.gStatusStrings"),
            wait_reasons: strings("runtime.waitReasonStrings"),
        }
    }
}

fn read_unsigned(stop: &dyn RuntimeStop, address: VirtualAddress, size: usize) -> Option<u64> {
    let mut bytes = [0; 8];
    stop.read(address, bytes.get_mut(..size)?)
        .then(|| u64::from_le_bytes(bytes))
}

fn word(stop: &dyn RuntimeStop, address: VirtualAddress) -> Option<u64> {
    read_unsigned(stop, address, 8)
}

fn read_labels(stop: &dyn RuntimeStop, layout: &Labels, g: u64) -> Result<TaskLabels, Arc<str>> {
    let at = |address: u64| VirtualAddress::new(address);
    let set = word(stop, at(g.wrapping_add(layout.g_labels))).ok_or("g.labels is unreadable")?;
    if set == 0 {
        return Ok(Vec::new());
    }

    let layout = layout.set.as_ref().map_err(Arc::clone)?;
    let list = set.wrapping_add(layout.list);
    let (array, length) = word(stop, at(list))
        .zip(word(stop, at(list.wrapping_add(8))))
        .ok_or("the label set is unreadable")?;
    if length > MAX_LABELS {
        return Err(format!("{length} labels are more than {MAX_LABELS}").into());
    }

    (0..length)
        .map(|index| {
            let label = array.wrapping_add(index.wrapping_mul(layout.stride));
            let text = |offset: u64| {
                string(stop, at(label.wrapping_add(offset)))
                    .ok_or_else(|| Arc::<str>::from(format!("label {index} is unreadable")))
            };

            Ok((text(layout.key)?, text(layout.value)?))
        })
        .collect()
}

fn string(stop: &dyn RuntimeStop, header: VirtualAddress) -> Option<Arc<str>> {
    let data = word(stop, header)?;
    let length = word(stop, VirtualAddress::new(header.get().wrapping_add(8)))?;
    let mut bytes = vec![
        0;
        usize::try_from(length)
            .ok()
            .filter(|length| *length <= 256)?
    ];
    stop.read(VirtualAddress::new(data), &mut bytes)
        .then_some(())?;
    String::from_utf8(bytes).ok().map(Arc::from)
}

#[cfg(test)]
mod tests;
