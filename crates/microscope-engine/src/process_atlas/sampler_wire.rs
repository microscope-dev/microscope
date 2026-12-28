//! OS-neutral wire layouts and decoders for in-kernel/userspace interpreted and
//! Go stack snapshots (Python, V8, and Go).

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use microscope_lang_node::{Constant as V8Constant, Field as V8Field, V8Layout};
use microscope_lang_python::{Constant, Field, PythonLayout};

pub(crate) const RECORD_PY_STACK: u32 = 9;
pub(crate) const RECORD_V8_STACK: u32 = 10;
pub(crate) const RECORD_GO_STACK: u32 = 12;
pub(crate) const RECORD_MOMENT: u32 = 13;
pub(crate) const ABSENT: u32 = u32::MAX;

pub const NO_OFFSET: i32 = i32::MIN;

// CPython wire bounds and enum discriminants (verified against `records.h` & `python.bpf.h`).
pub(crate) const PY_FRAMES: usize = 256;
pub(crate) const PY_SEARCH: usize = 1024;
pub(crate) const PY_END_COMPLETE: u8 = 0;
pub(crate) const PY_END_BOUNDED: u8 = 1;
pub(crate) const PY_END_UNREADABLE: u8 = 2;
pub(crate) const PY_END_NO_LAYOUT: u8 = 3;
pub(crate) const PY_END_NO_THREAD: u8 = 4;
pub(crate) const PY_END_STALE: u8 = 5;
pub(crate) const PY_END_BEFORE_BASE: u8 = 6;
pub(crate) const PY_GIL_UNKNOWN: u8 = 0;
pub(crate) const PY_GIL_HELD: u8 = 1;
pub(crate) const PY_GIL_WAITING: u8 = 2;
pub(crate) const PY_GIL_RELEASED: u8 = 3;
pub(crate) const PY_GIL_OFF: u8 = 4;

// V8 wire bounds and enum discriminants (verified against `records.h` & `v8.bpf.h`).
pub(crate) const V8_FRAMES: usize = 256;
pub(crate) const V8_STEPS: usize = 512;
pub(crate) const V8_END_COMPLETE: u8 = 0;
pub(crate) const V8_END_BOUNDED: u8 = 1;
pub(crate) const V8_END_UNREADABLE: u8 = 2;
pub(crate) const V8_END_NO_LAYOUT: u8 = 3;
pub(crate) const V8_ISOLATE_NOT_READ: u8 = 0;
pub(crate) const V8_ISOLATE_READ: u8 = 1;
pub(crate) const V8_ISOLATE_UNREADABLE: u8 = 2;

// Go wire constants (verified against `records.h` & `go.bpf.h`).
/// A function that calls the vDSO has its own frame this far below the stack
/// pointer it keeps, which is its caller's.
pub(crate) const GO_VDSO_FRAME: u64 = 128;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawRecord {
    pub(crate) kind: u32,
    pub(crate) size: u32,
    pub(crate) tid: u32,
    pub(crate) tgid: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawMomentRecord {
    pub(crate) header: RawRecord,
    pub(crate) syscall: u64,
    pub(crate) abi: u32,
    pub(crate) known: u32,
    pub(crate) regs: [u64; 17],
    pub(crate) asked: u32,
    pub(crate) copied: u32,
}

/// Where a sample found its thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment<'a> {
    pub syscall: Option<crate::syscalls::SyscallId>,

    /// The thread's own registers in DWARF order, or `None` if the kernel had yet to
    /// save them.
    pub registers: Option<[u64; 17]>,

    pub stack: &'a [u8],

    /// How much of the stack was wanted.
    pub asked: u32,
}

#[must_use]
pub fn is_moment(bytes: &[u8]) -> bool {
    kind(bytes) == Some(RECORD_MOMENT)
}

/// perf leaves a record's bytes at any alignment.
fn kind(bytes: &[u8]) -> Option<u32> {
    RawRecord::read_from_prefix(bytes)
        .ok()
        .map(|(record, _)| record.kind)
}

fn copied<'a>(
    bytes: &'a [u8],
    header: &RawRecord,
    (record, copied): (usize, u32),
) -> Result<&'a [u8], Malformed> {
    let copied = usize::try_from(copied).map_err(|_| Malformed)?;
    let end = record.checked_add(copied).ok_or(Malformed)?;
    if usize::try_from(header.size).ok() != Some(end) {
        return Err(Malformed);
    }
    bytes.get(record..end).ok_or(Malformed)
}

pub fn decode_moment(bytes: &[u8]) -> Result<Moment<'_>, Malformed> {
    use crate::syscalls::{Abi, SyscallId};

    let (record, _) = RawMomentRecord::read_from_prefix(bytes).map_err(|_| Malformed)?;
    if record.header.kind != RECORD_MOMENT {
        return Err(Malformed);
    }
    let size = size_of::<RawMomentRecord>();
    let stack = copied(bytes, &record.header, (size, record.copied))?;

    let abi = match record.abi {
        0 => Some(Abi::X86_64),
        1 => Some(Abi::X86_32),
        2 => Some(Abi::X32),
        3 => None,
        _ => return Err(Malformed),
    };
    let syscall = abi.zip(u32::try_from(record.syscall).ok());
    Ok(Moment {
        syscall: syscall.map(|(abi, number)| {
            let marked = if abi == Abi::X32 { 1 << 30 } else { 0 };
            SyscallId::new(abi, number & !marked)
        }),
        registers: (record.known != 0).then_some(record.regs),
        stack,
        asked: record.asked,
    })
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawPyLayout {
    pub(crate) thread_native_id: u32,
    pub(crate) thread_current_frame: u32,
    pub(crate) cframe_current_frame: u32,
    pub(crate) thread_base_frame: u32,
    pub(crate) thread_running_task: u32,
    pub(crate) thread_holds_gil: u32,
    pub(crate) thread_gil_requested: u32,
    pub(crate) thread_interp: u32,
    pub(crate) interp_ceval_gil: u32,
    pub(crate) gil_locked: u32,
    pub(crate) gil_holder: u32,
    pub(crate) gil_enabled: u32,
    pub(crate) frame_executable: u32,
    pub(crate) frame_previous: u32,
    pub(crate) frame_instruction: u32,
    pub(crate) frame_owner: u32,
    pub(crate) frame_tlbc_index: u32,
    pub(crate) code_qualname: u32,
    pub(crate) code_firstlineno: u32,
    pub(crate) code_linetable: u32,
    pub(crate) code_code_adaptive: u32,
    pub(crate) code_tlbc: u32,
    pub(crate) code_array_size: u32,
    pub(crate) code_array_entries: u32,
    pub(crate) stack_refs: u32,
    pub(crate) owner_entry: u32,
    pub(crate) runtime_interpreters_head: u32,
    pub(crate) interp_next: u32,
    pub(crate) interp_threads_head: u32,
    pub(crate) thread_next: u32,
    pub(crate) frame_function: u32,
    pub(crate) pad: u32,
    pub(crate) runtime: u64,
    pub(crate) ns_dev: u64,
    pub(crate) ns_ino: u64,
}

impl RawPyLayout {
    pub fn of_process(self, pid: u32, runtime: u64) -> Result<Self, String> {
        let (ns_dev, ns_ino) = crate::backend::pid_namespace_id(pid)?;
        Ok(Self {
            runtime,
            ns_dev,
            ns_ino,
            ..self
        })
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawPyFrame {
    pub code: u64,
    pub qualname: u64,
    pub linetable: u64,
    pub function: u64,
    pub offset: i32,
    pub first_line: i32,
    pub owner: u32,
    pub(crate) pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawPyStackRecord {
    pub(crate) header: RawRecord,
    pub(crate) state: u64,
    pub(crate) running_task: u64,
    pub(crate) frames: u32,
    pub(crate) end: u8,
    pub(crate) gil: u8,
    pub(crate) pad: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawV8Layout {
    pub(crate) fp_function: i32,
    pub(crate) fp_marker: i32,
    pub(crate) fp_bytecode_array: i32,
    pub(crate) fp_bytecode_offset: i32,
    pub(crate) heap_object_tag_mask: u32,
    pub(crate) heap_object_tag: u32,
    pub(crate) smi_tag_mask: u32,
    pub(crate) smi_tag: u32,
    pub(crate) object_map: u32,
    pub(crate) map_instance_type: u32,
    pub(crate) first_function_type: u32,
    pub(crate) last_function_type: u32,
    pub(crate) shared_type: u32,
    pub(crate) script_type: u32,
    pub(crate) function_shared: u32,
    pub(crate) shared_script: u32,
    pub(crate) shared_literal_id: u32,
    pub(crate) script_id: u32,
    pub(crate) isolate_place: u32,
    pub(crate) isolate_pad: u32,
    pub(crate) isolate_offset: i64,
    pub(crate) isolate_slot: u64,
}

pub(crate) const V8_ISOLATE_UNPLACED: u32 = 0;
pub(crate) const V8_ISOLATE_OFFSET: u32 = 1;
pub(crate) const V8_ISOLATE_SLOT: u32 = 2;
pub(crate) const V8_ISOLATE_MACHO_TLV: u32 = 3;

impl RawV8Layout {
    pub const fn place_isolate(
        &mut self,
        place: crate::ThreadLocal,
        bias: crate::LoadBias,
    ) -> Result<(), &'static str> {
        match place {
            crate::ThreadLocal::Offset(offset) => {
                self.isolate_place = V8_ISOLATE_OFFSET;
                self.isolate_offset = offset;
            }
            crate::ThreadLocal::Slot(slot) => {
                self.isolate_place = V8_ISOLATE_SLOT;
                self.isolate_slot = bias.wrapping_load(slot).get();
            }
            crate::ThreadLocal::MachOTlv(descriptor) => {
                self.isolate_place = V8_ISOLATE_MACHO_TLV;
                self.isolate_slot = bias.wrapping_load(descriptor).get();
            }
            crate::ThreadLocal::Dynamic(_) => {
                return Err(
                    "the module keeps the current isolate in a dynamic TLS block, \
                            which the BPF walker does not read",
                );
            }
        }
        Ok(())
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawV8Frame {
    pub fp: u64,
    pub pc: u64,
    pub function: u64,
    pub shared: u64,
    pub script: u64,
    pub script_id: u64,
    pub bytecode: u64,
    pub bytecode_offset: u64,
    pub literal_id: i32,
    pub at_instruction: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawV8StackRecord {
    pub(crate) header: RawRecord,
    pub(crate) frames: u32,
    pub(crate) end: u8,
    pub(crate) isolate_read: u8,
    pub(crate) pad: [u8; 2],
    pub(crate) isolate: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V8Isolate {
    NotRead,
    Read(u64),
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V8End {
    Complete,
    Bounded,
    Unreadable,
    NoLayout,
}

#[derive(Debug, Clone, Copy)]
pub struct V8Stack<'a> {
    pub end: V8End,
    pub isolate: V8Isolate,
    pub frames: &'a [RawV8Frame],
}

#[must_use]
pub fn is_v8(bytes: &[u8]) -> bool {
    RawRecord::ref_from_prefix(bytes).is_ok_and(|(record, _)| record.kind == RECORD_V8_STACK)
}

pub fn decode_v8(bytes: &[u8]) -> Result<V8Stack<'_>, Malformed> {
    let (record, rest) = RawV8StackRecord::ref_from_prefix(bytes).map_err(|_| Malformed)?;
    let size = usize::try_from(record.header.size).map_err(|_| Malformed)?;
    if record.header.kind != RECORD_V8_STACK || size > bytes.len() {
        return Err(Malformed);
    }
    let count = usize::try_from(record.frames).map_err(|_| Malformed)?;
    let frames_bytes = count
        .checked_mul(size_of::<RawV8Frame>())
        .filter(|bytes| size_of::<RawV8StackRecord>() + bytes == size)
        .ok_or(Malformed)?;
    let frames = <[RawV8Frame]>::ref_from_bytes(rest.get(..frames_bytes).ok_or(Malformed)?)
        .map_err(|_| Malformed)?;
    let end = match record.end {
        V8_END_COMPLETE => V8End::Complete,
        V8_END_BOUNDED => V8End::Bounded,
        V8_END_UNREADABLE => V8End::Unreadable,
        V8_END_NO_LAYOUT => V8End::NoLayout,
        _ => return Err(Malformed),
    };
    let isolate = match record.isolate_read {
        V8_ISOLATE_NOT_READ => V8Isolate::NotRead,
        V8_ISOLATE_READ => V8Isolate::Read(record.isolate),
        V8_ISOLATE_UNREADABLE => V8Isolate::Unreadable,
        _ => return Err(Malformed),
    };
    Ok(V8Stack {
        end,
        isolate,
        frames,
    })
}

pub fn v8_layout(layout: &V8Layout) -> Result<RawV8Layout, &'static str> {
    let constant = |constant: V8Constant| {
        layout
            .constant(constant)
            .ok_or_else(|| constant.name())
            .and_then(|value| u32::try_from(value).map_err(|_| constant.name()))
    };
    let slot = |constant: V8Constant| {
        layout
            .constant(constant)
            .ok_or_else(|| constant.name())
            .and_then(|value| i32::try_from(value).map_err(|_| constant.name()))
    };
    let field = |field: V8Field| {
        layout
            .field(field)
            .ok_or_else(|| field.name())
            .and_then(|offset| u32::try_from(offset).map_err(|_| field.name()))
    };
    Ok(RawV8Layout {
        fp_function: slot(V8Constant::OffFpFunction)?,
        fp_marker: slot(V8Constant::OffFpContextOrFrameType)?,
        fp_bytecode_array: slot(V8Constant::OffFpBytecodeArray)?,
        fp_bytecode_offset: slot(V8Constant::OffFpBytecodeOffset)?,
        heap_object_tag_mask: constant(V8Constant::HeapObjectTagMask)?,
        heap_object_tag: constant(V8Constant::HeapObjectTag)?,
        smi_tag_mask: constant(V8Constant::SmiTagMask)?,
        smi_tag: constant(V8Constant::SmiTag)?,
        object_map: field(V8Field::HeapObjectMap)?,
        map_instance_type: field(V8Field::MapInstanceType)?,
        first_function_type: constant(V8Constant::FirstJSFunctionType)?,
        last_function_type: constant(V8Constant::LastJSFunctionType)?,
        shared_type: constant(V8Constant::SharedFunctionInfoType)?,
        script_type: constant(V8Constant::ScriptType)?,
        function_shared: field(V8Field::JSFunctionSharedFunctionInfo)?,
        shared_script: field(V8Field::SharedFunctionInfoScript)?,
        shared_literal_id: field(V8Field::SharedFunctionInfoFunctionLiteralId)?,
        script_id: field(V8Field::ScriptId)?,
        isolate_place: V8_ISOLATE_UNPLACED,
        isolate_pad: 0,
        isolate_offset: 0,
        isolate_slot: 0,
    })
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawGoLayout {
    pub(crate) g_m: u32,
    pub(crate) g_stack_lo: u32,
    pub(crate) g_stack_hi: u32,
    pub(crate) sched_sp: u32,
    pub(crate) sched_pc: u32,
    pub(crate) sched_bp: u32,
    pub(crate) sched_lr: u32,
    pub(crate) m_g0: u32,
    pub(crate) m_curg: u32,
    pub(crate) m_vdso_sp: u32,
    pub(crate) tls_place: u32,
    pub(crate) pad: u32,
    pub(crate) tls_offset: i64,
    pub(crate) tls_slot: u64,
}

pub(crate) const GO_TLS_UNPLACED: u32 = 0;
pub(crate) const GO_TLS_OFFSET: u32 = 1;
pub(crate) const GO_TLS_SLOT: u32 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawGoStackRecord {
    pub(crate) header: RawRecord,
    pub(crate) g: u64,
    pub(crate) g0: u64,
    pub(crate) g0_lo: u64,
    pub(crate) g0_hi: u64,
    pub(crate) g0_sp: u64,
    pub(crate) vdso_sp: u64,
    pub(crate) curg: u64,
    pub(crate) lo: u64,
    pub(crate) hi: u64,
    pub(crate) sched_sp: u64,
    pub(crate) sched_pc: u64,
    pub(crate) sched_bp: u64,
    pub(crate) sched_lr: u64,
    pub(crate) copied_from: u64,
    pub(crate) copied: u32,
    pub(crate) read: u32,
}

/// The stacks a Go thread had when it was sampled, with what was copied of the
/// goroutine's if the thread was off it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoStack<'a> {
    record: RawGoStackRecord,
    stack: &'a [u8],
}

#[must_use]
pub fn is_go(bytes: &[u8]) -> bool {
    kind(bytes) == Some(RECORD_GO_STACK)
}

pub fn decode_go(bytes: &[u8]) -> Result<GoStack<'_>, Malformed> {
    let (record, _) = RawGoStackRecord::read_from_prefix(bytes).map_err(|_| Malformed)?;
    if record.header.kind != RECORD_GO_STACK {
        return Err(Malformed);
    }
    let size = size_of::<RawGoStackRecord>();
    let stack = copied(bytes, &record.header, (size, record.copied))?;
    Ok(GoStack { record, stack })
}

/// The stacks `bytes` holds, unless they are of another runtime or could not be read.
#[must_use]
pub fn go_stacks(bytes: Option<&[u8]>) -> Option<GoStack<'_>> {
    bytes
        .and_then(|bytes| decode_go(bytes).ok())
        .filter(|stacks| stacks.record.read != 0)
}

impl GoStack<'_> {
    fn copied(&self, address: u64) -> Option<u64> {
        let offset = usize::try_from(address.checked_sub(self.record.copied_from)?).ok()?;
        let word = self.stack.get(offset..offset.checked_add(8)?)?;
        Some(u64::from_le_bytes(word.try_into().ok()?))
    }
}

impl crate::unwind::sample::OtherStacks for GoStack<'_> {
    fn read_u64(&self, address: crate::VirtualAddress) -> Option<u64> {
        self.copied(address.get())
    }

    fn cross(
        &self,
        image: &crate::ModuleImage,
        function: crate::ImageAddress,
        registers: &crate::unwind::RegisterFile,
        after_call: bool,
        stack: &mut dyn crate::unwind::MemoryReader,
    ) -> Option<crate::unwind::Crossing> {
        let thread = SampledGoThread {
            go: self,
            stack: stack.into(),
        };
        let name = image.symbolize(function).map(|location| location.name);
        crate::runtime_model::cross_go_stacks(
            image.target().architecture,
            name.as_deref(),
            registers,
            after_call,
            &thread,
        )
        .ok()
    }
}

struct SampledGoThread<'go, 'stack> {
    go: &'go GoStack<'go>,
    stack: std::cell::RefCell<&'stack mut (dyn crate::unwind::MemoryReader + 'stack)>,
}

impl crate::runtime_model::GoThread for SampledGoThread<'_, '_> {
    fn read(&self, address: u64) -> Option<u64> {
        let address = crate::VirtualAddress::new(address);
        self.stack.borrow_mut().read_u64(address)
    }

    fn system(&self) -> Result<crate::runtime_model::SystemStack, std::sync::Arc<str>> {
        let record = &self.go.record;
        if record.g == 0 {
            return Err("the thread runs no goroutine".into());
        }
        Ok(crate::runtime_model::SystemStack {
            stack: record.g0_lo..record.g0_hi,
            sp: record.g0_sp,
        })
    }

    fn goroutine(&self) -> Result<Option<crate::runtime_model::Goroutine>, std::sync::Arc<str>> {
        let record = &self.go.record;
        Ok(
            (record.curg != 0).then_some(crate::runtime_model::Goroutine {
                g: record.curg,
                stack: record.lo..record.hi,
                sp: record.sched_sp,
                pc: record.sched_pc,
                bp: record.sched_bp,
                lr: Some(record.sched_lr).filter(|&lr| lr != 0),
            }),
        )
    }

    fn stack_of(&self, g: u64) -> Result<std::ops::Range<u64>, std::sync::Arc<str>> {
        let record = &self.go.record;
        if g == record.curg {
            Ok(record.lo..record.hi)
        } else {
            Err("the sample has another goroutine's stack".into())
        }
    }

    fn vdso_sp(&self) -> Result<u64, std::sync::Arc<str>> {
        Ok(self.go.record.vdso_sp)
    }
}

pub fn go_layout(
    layout: &crate::runtime_model::GoStackLayout,
    bias: Option<crate::LoadBias>,
) -> Result<RawGoLayout, &'static str> {
    let offset = |value: u64| u32::try_from(value).map_err(|_| "field offset exceeds u32");
    let (tls_place, tls_offset, tls_slot) = match layout.tls_g {
        crate::ThreadLocal::Offset(offset) => (GO_TLS_OFFSET, offset, 0),
        crate::ThreadLocal::Slot(slot) => {
            let bias = bias.ok_or("runtime.tlsg slot is not yet mapped")?;
            (GO_TLS_SLOT, 0, bias.wrapping_load(slot).get())
        }
        crate::ThreadLocal::Dynamic(_) | crate::ThreadLocal::MachOTlv(_) => {
            return Err("runtime.tlsg uses dynamic/Mach-O TLS, which the BPF walker does not read");
        }
    };
    debug_assert_ne!(tls_place, GO_TLS_UNPLACED);
    Ok(RawGoLayout {
        g_m: offset(layout.g_m)?,
        g_stack_lo: offset(layout.g_stack_lo)?,
        g_stack_hi: offset(layout.g_stack_hi)?,
        sched_sp: offset(layout.sched_sp)?,
        sched_pc: offset(layout.sched_pc)?,
        sched_bp: offset(layout.sched_bp)?,
        sched_lr: offset(layout.sched_lr.unwrap_or(0))?,
        m_g0: offset(layout.m_g0)?,
        m_curg: offset(layout.m_curg)?,
        m_vdso_sp: offset(layout.m_vdso_sp)?,
        tls_place,
        pad: 0,
        tls_offset,
        tls_slot,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackEnd {
    Complete,
    Bounded,
    Unreadable,
    NoLayout,
    NoThread,
    Stale,
    BeforeBase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gil {
    Unknown,
    Held,
    Waiting,
    Released,
    Off,
}

#[derive(Debug, Clone, Copy)]
pub struct PyStack<'a> {
    pub running_task: Option<u64>,
    pub end: StackEnd,
    pub gil: Gil,
    pub frames: &'a [RawPyFrame],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the BPF engine wrote a malformed record")]
pub struct Malformed;

pub fn decode(bytes: &[u8]) -> Result<PyStack<'_>, Malformed> {
    let (record, rest) = RawPyStackRecord::ref_from_prefix(bytes).map_err(|_| Malformed)?;
    let size = usize::try_from(record.header.size).map_err(|_| Malformed)?;
    if record.header.kind != RECORD_PY_STACK || size > bytes.len() {
        return Err(Malformed);
    }

    let count = usize::try_from(record.frames).map_err(|_| Malformed)?;
    let frames_bytes = count
        .checked_mul(size_of::<RawPyFrame>())
        .filter(|bytes| size_of::<RawPyStackRecord>() + bytes == size)
        .ok_or(Malformed)?;
    let frames = <[RawPyFrame]>::ref_from_bytes(rest.get(..frames_bytes).ok_or(Malformed)?)
        .map_err(|_| Malformed)?;

    let end = match record.end {
        PY_END_COMPLETE => StackEnd::Complete,
        PY_END_BOUNDED => StackEnd::Bounded,
        PY_END_UNREADABLE => StackEnd::Unreadable,
        PY_END_NO_LAYOUT => StackEnd::NoLayout,
        PY_END_NO_THREAD => StackEnd::NoThread,
        PY_END_STALE => StackEnd::Stale,
        PY_END_BEFORE_BASE => StackEnd::BeforeBase,
        _ => return Err(Malformed),
    };

    let gil = match record.gil {
        PY_GIL_UNKNOWN => Gil::Unknown,
        PY_GIL_HELD => Gil::Held,
        PY_GIL_WAITING => Gil::Waiting,
        PY_GIL_RELEASED => Gil::Released,
        PY_GIL_OFF => Gil::Off,
        _ => return Err(Malformed),
    };

    Ok(PyStack {
        running_task: Some(record.running_task).filter(|task| *task != 0),
        end,
        gil,
        frames,
    })
}

pub fn process_layout(
    layout: Result<&PythonLayout, &str>,
    runtime: Option<crate::VirtualAddress>,
    pid: u32,
) -> Result<RawPyLayout, String> {
    let layout =
        self::layout(layout?).map_err(|field| format!("CPython's layout has no {field}"))?;
    let runtime = runtime.ok_or("CPython's runtime state lies outside the process")?;
    layout.of_process(pid, runtime.get())
}

pub fn layout(layout: &PythonLayout) -> Result<RawPyLayout, &'static str> {
    let optional = |field: Field| {
        layout
            .field(field)
            .and_then(|offset| u32::try_from(offset).ok())
            .unwrap_or(ABSENT)
    };

    let needed = |field: Field| match optional(field) {
        ABSENT => Err(field.name()),
        offset => Ok(offset),
    };

    let within_gil = |field: Field| {
        let (Some(offset), Some(gil)) = (layout.field(field), layout.field(Field::InterpreterGil))
        else {
            return ABSENT;
        };

        offset
            .checked_sub(gil)
            .and_then(|offset| u32::try_from(offset).ok())
            .unwrap_or(ABSENT)
    };

    Ok(RawPyLayout {
        thread_native_id: needed(Field::ThreadNativeId)?,
        thread_current_frame: needed(Field::ThreadCurrentFrame)?,
        cframe_current_frame: optional(Field::CframeCurrentFrame),
        thread_base_frame: optional(Field::ThreadBaseFrame),
        thread_running_task: optional(Field::ThreadAsyncioRunningTask),
        thread_holds_gil: optional(Field::ThreadHoldsGil),
        thread_gil_requested: optional(Field::ThreadGilRequested),
        thread_interp: optional(Field::ThreadInterp),
        interp_ceval_gil: optional(Field::InterpreterCevalGil),
        gil_locked: within_gil(Field::InterpreterGilLocked),
        gil_holder: within_gil(Field::InterpreterGilHolder),
        gil_enabled: optional(Field::GilEnabled),
        frame_executable: needed(Field::FrameExecutable)?,
        frame_previous: needed(Field::FramePrevious)?,
        frame_instruction: needed(Field::FrameInstruction)?,
        frame_owner: needed(Field::FrameOwner)?,
        frame_tlbc_index: optional(Field::FrameTlbcIndex),
        code_qualname: needed(Field::CodeQualname)?,
        code_firstlineno: needed(Field::CodeFirstlineno)?,
        code_linetable: needed(Field::CodeLinetable)?,
        code_code_adaptive: needed(Field::CodeCodeAdaptive)?,
        code_tlbc: optional(Field::CodeTlbc),
        code_array_size: optional(Field::CodeArraySize),
        code_array_entries: optional(Field::CodeArrayEntries),
        stack_refs: u32::from(layout.constant(Constant::StackRefs)),
        owner_entry: u32::from(layout.constant(Constant::OwnerEntry)),
        runtime_interpreters_head: optional(Field::RuntimeInterpretersHead),
        interp_next: optional(Field::InterpreterNext),
        interp_threads_head: optional(Field::InterpreterThreadsHead),
        thread_next: optional(Field::ThreadNext),
        frame_function: optional(Field::FrameFunction),
        pad: 0,
        runtime: 0,
        ns_dev: 0,
        ns_ino: 0,
    })
}
