//! Finds a Go thread's caller where one of the runtime's functions moved it to another
//! stack, for the debugger at a stop and the profiler in a sample.
//!
//! The function says where it saved the caller. Whether it has moved yet is shown only
//! by which stack the thread's stack pointer is on.

use std::ops::Range;
use std::sync::Arc;

use microscope_core::Architecture;
use microscope_debuginfo::unwind::{Crossing, DwarfRegister, RegisterFile};

use super::GoArchRegs;

type Reason = Arc<str>;

/// The goroutine a thread runs, with the registers it saved when it last left its stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Goroutine {
    pub g: u64,
    pub stack: Range<u64>,

    pub sp: u64,
    pub pc: u64,
    pub bp: u64,
    pub lr: Option<u64>,
}

/// The stack a thread's scheduler runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemStack {
    pub stack: Range<u64>,

    /// Where C's call into Go left it.
    pub sp: u64,
}

/// What a thread's `m` and goroutines hold of its stacks, all at one moment.
pub trait GoThread {
    fn read(&self, address: u64) -> Option<u64>;

    fn system(&self) -> Result<SystemStack, Reason>;

    /// `None` while the scheduler has yet to give the thread one.
    fn goroutine(&self) -> Result<Option<Goroutine>, Reason>;

    fn stack_of(&self, g: u64) -> Result<Range<u64>, Reason>;

    /// Zero unless the thread is calling the vDSO.
    fn vdso_sp(&self) -> Result<u64, Reason>;
}

/// Finds the caller of a function that switches stacks, from its frame's registers.
///
/// Returns [`Crossing::Stay`] where the caller is on the stack the thread is on, and
/// [`Crossing::Outermost`] where it has none: at the start of a thread, and while the
/// scheduler runs no goroutine.
pub fn cross(
    architecture: Architecture,
    function: Option<&str>,
    frame: &RegisterFile,
    after_call: bool,
    thread: &dyn GoThread,
) -> Result<Crossing, Reason> {
    let regs = GoArchRegs::for_arch(architecture);
    let register = |number: DwarfRegister, name: &str| {
        frame
            .get(number)
            .ok_or_else(|| Reason::from(format!("the frame's {name} is unknown")))
    };
    let function = function.map(|name| name.strip_suffix(".abi0").unwrap_or(name));
    let sp = register(regs.sp, regs.sp_name)?;

    match function {
        Some("runtime.systemstack") => {
            if !thread.system()?.stack.contains(&sp) {
                return Ok(Crossing::Stay);
            }
            Ok(match thread.goroutine()? {
                Some(goroutine) => Crossing::Resume(called_from(&goroutine, frame, &regs)?),
                None => Crossing::Outermost,
            })
        }
        Some("runtime.asmcgocall") => {
            let system = thread.system()?;
            if !system.stack.contains(&sp) {
                return Ok(Crossing::Stay);
            }
            if after_call {
                return asmcgocall_caller(architecture, frame, sp, thread);
            }
            if !starts_system_stack(&system, sp) {
                return Ok(asmcgocall_beside(architecture, frame, sp, thread));
            }

            // On either side of its call, what it saves on the system stack is not there.
            // It saves the goroutine's registers before it leaves, as `systemstack` does.
            Ok(match thread.goroutine()? {
                Some(goroutine) if goroutine.sp != 0 => {
                    Crossing::Resume(called_from(&goroutine, frame, &regs)?)
                }
                _ => Crossing::Stay,
            })
        }
        Some("runtime.cgocallback") => cgocallback_caller(frame, sp, &regs, thread),
        // These leave the goroutine for good: it goes on from where they were called.
        Some("runtime.mcall" | "runtime.morestack" | "runtime.morestack_noctxt") => {
            if !thread.system()?.stack.contains(&sp) && !return_address_lost(frame, &regs) {
                return Ok(Crossing::Stay);
            }
            Ok(match thread.goroutine()? {
                Some(goroutine) => {
                    let mut registers = saved(&goroutine, &regs)?;
                    registers.set(regs.pc, resumes_at(&goroutine)?);
                    Crossing::Continue(registers)
                }
                None => Crossing::Outermost,
            })
        }
        Some("gogo" | "runtime.gogo") => gogo_target(frame, sp, &regs, thread),
        // These keep their stack pointer in a register while they call the vDSO. They
        // align it for that, and move to the thread's stack if they are not on it.
        Some("runtime.nanotime1" | "runtime.walltime" | "time.now" | "runtime.vgetrandom1") => {
            let (saved, name) = regs.vdso_saved_sp;
            let own = register(saved, name)?;
            let calling = thread.vdso_sp()? != 0
                && (thread.system()?.stack.contains(&own)
                    || thread
                        .goroutine()?
                        .is_some_and(|goroutine| goroutine.stack.contains(&own)));
            if !calling {
                return Ok(Crossing::Stay);
            }
            let mut registers = frame.clone();
            registers.set(regs.sp, own);
            Ok(Crossing::Resume(registers))
        }
        // The new thread is on the stack `clone` was given for it.
        Some("runtime.clone") => {
            let (argument, name) = regs.clone_stack_arg;
            Ok(if sp == register(argument, name)? {
                Crossing::Outermost
            } else {
                Crossing::Stay
            })
        }
        name => Err(format!(
            "{} switches stacks in a way microscope does not follow",
            name.unwrap_or("the function")
        )
        .into()),
    }
}

/// Whether a function with no frame has called another, which on arm64 replaces its own
/// return address with one just behind it. The runtime's have saved theirs by then: they
/// call `save_g` between that and moving to the other stack.
fn return_address_lost(frame: &RegisterFile, regs: &GoArchRegs) -> bool {
    const PAST_CALL: u64 = 32;

    let returns_to = regs.lr.and_then(|lr| frame.get(lr));
    let (Some(returns_to), Some(pc)) = (returns_to, frame.get(regs.pc)) else {
        return false;
    };
    pc.checked_sub(returns_to)
        .is_some_and(|past| past < PAST_CALL)
}

fn resumes_at(goroutine: &Goroutine) -> Result<u64, Reason> {
    if goroutine.pc == 0 {
        return Err("the thread's goroutine saved no instruction".into());
    }
    Ok(goroutine.pc)
}

fn saved(goroutine: &Goroutine, regs: &GoArchRegs) -> Result<RegisterFile, Reason> {
    if goroutine.sp == 0 {
        return Err("the thread's goroutine saved no registers when it switched".into());
    }
    let mut registers = RegisterFile::new([(regs.sp, goroutine.sp)]);
    if goroutine.bp != 0 {
        registers.set(regs.fp, goroutine.bp);
    }
    if let (Some(lr), Some(value)) = (regs.lr, goroutine.lr.filter(|&lr| lr != 0)) {
        registers.set(lr, value);
    }
    Ok(registers)
}

/// The registers of a function's frame on the goroutine's stack, which it will return to.
fn called_from(
    goroutine: &Goroutine,
    frame: &RegisterFile,
    regs: &GoArchRegs,
) -> Result<RegisterFile, Reason> {
    let mut registers = saved(goroutine, regs)?;
    let pc = frame
        .get(regs.pc)
        .ok_or("the frame's instruction is unknown")?;
    registers.set(regs.pc, pc);
    Ok(registers)
}

/// C calls Go on the system stack, and Go runs the callback on the goroutine's.
fn cgocallback_caller(
    frame: &RegisterFile,
    sp: u64,
    regs: &GoArchRegs,
    thread: &dyn GoThread,
) -> Result<Crossing, Reason> {
    let system = thread.system()?;
    if system.stack.contains(&sp) {
        return Ok(Crossing::Stay);
    }
    if !system.stack.contains(&system.sp) {
        return Err(format!(
            "cgocallback's frame at {:#x} is not on the system stack",
            system.sp
        )
        .into());
    }

    let mut registers = frame.clone();
    registers.set(regs.sp, system.sp);
    Ok(Crossing::Resume(registers))
}

/// Once `gogo` is on the goroutine's stack, it is about to jump to where that goes on. On
/// arm64 it loses its caller just before, with the goroutine's registers yet to be loaded.
fn gogo_target(
    frame: &RegisterFile,
    sp: u64,
    regs: &GoArchRegs,
    thread: &dyn GoThread,
) -> Result<Crossing, Reason> {
    let before = thread.system()?.stack.contains(&sp);
    if before && !return_address_lost(frame, regs) {
        return Ok(Crossing::Stay);
    }
    let Some(goroutine) = thread.goroutine()? else {
        return Ok(Crossing::Outermost);
    };
    if before {
        let mut registers = saved(&goroutine, regs)?;
        registers.set(regs.pc, resumes_at(&goroutine)?);
        return Ok(Crossing::Begin(registers));
    }

    let mut registers = RegisterFile::new([(regs.sp, sp)]);
    let bp = frame.get(regs.fp).filter(|bp| goroutine.stack.contains(bp));
    if let Some(bp) = bp.or_else(|| Some(goroutine.bp).filter(|&bp| bp != 0)) {
        registers.set(regs.fp, bp);
    }
    if let (Some(lr), Some(value)) = (regs.lr, goroutine.lr) {
        registers.set(lr, value);
    }
    registers.set(regs.pc, resumes_at(&goroutine)?);
    Ok(Crossing::Begin(registers))
}

/// Whether `asmcgocall` moved to the system stack from a goroutine's: it takes that up
/// where it was last left, and then aligns its own 16 bytes there.
fn starts_system_stack(system: &SystemStack, sp: u64) -> bool {
    const OWN: u64 = 32;
    system.sp.checked_sub(sp).is_some_and(|below| below < OWN)
}

/// Where the runtime calls `asmcgocall` on the system stack, its caller is there too. On
/// macOS it calls all of the system's libraries so.
fn asmcgocall_beside(
    architecture: Architecture,
    frame: &RegisterFile,
    sp: u64,
    thread: &dyn GoThread,
) -> Crossing {
    let (g_at, saved_at) = asmcgocall_slots(architecture);
    let read = |offset: u64| thread.read(sp.wrapping_add(offset));
    let kept = read(saved_at).filter(|kept| (1..=32).contains(&kept.wrapping_sub(sp)));
    match (read(g_at), kept) {
        (Some(0), Some(kept)) => {
            let mut registers = frame.clone();
            registers.set(GoArchRegs::for_arch(architecture).sp, kept);
            Crossing::Resume(registers)
        }
        _ => Crossing::Stay,
    }
}

/// Where on the system stack it keeps the goroutine, and its stack pointer or depth.
const fn asmcgocall_slots(architecture: Architecture) -> (u64, u64) {
    match architecture {
        Architecture::X86_64 => (8, 0),
        Architecture::Aarch64 => (0, 8),
    }
}

/// `asmcgocall` keeps the goroutine and how deep it was in its stack, which can move
/// while C runs, or for a call from the system stack no goroutine and its address there.
fn asmcgocall_caller(
    architecture: Architecture,
    frame: &RegisterFile,
    sp: u64,
    thread: &dyn GoThread,
) -> Result<Crossing, Reason> {
    let read = |offset: u64, what: &str| {
        thread
            .read(sp.wrapping_add(offset))
            .ok_or_else(|| Reason::from(format!("asmcgocall's {what} is unreadable")))
    };
    let (g_at, saved_at) = asmcgocall_slots(architecture);
    let g = read(g_at, "goroutine")?;
    let saved = read(saved_at, "saved stack pointer")?;
    let caller = if g == 0 {
        saved
    } else {
        let stack = thread.stack_of(g)?;
        stack
            .end
            .checked_sub(saved)
            .filter(|caller| stack.contains(caller))
            .ok_or_else(|| {
                format!("asmcgocall's goroutine {g:#x} was {saved:#x} deep in no stack it has")
            })?
    };

    let mut registers = frame.clone();
    registers.set(GoArchRegs::for_arch(architecture).sp, caller);
    Ok(Crossing::Resume(registers))
}

#[cfg(test)]
#[path = "crossing_tests.rs"]
mod tests;
