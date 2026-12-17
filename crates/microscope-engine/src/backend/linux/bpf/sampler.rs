//! `eBPF` `perf_event` sampler that walks `CPython` and `V8` stacks in-kernel and optionally
//! thins samples using an epoch-guarded probability threshold.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;

use aya::maps::{Array, HashMap, Map, MapData, PerCpuArray};
use aya::programs::PerfEvent;
use aya::{Ebpf, EbpfLoader};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use super::super::perf;
use microscope_lang_node::{Constant as V8Constant, Field as V8Field, V8Layout};
use microscope_lang_python::{Constant, Field, PythonLayout};

static OBJECT: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/sampler.bpf.o"));

const RECORD_PY_STACK: u32 = 9;

const RECORD_V8_STACK: u32 = 10;

const RECORD_GO_STACK: u32 = 12;

const ABSENT: u32 = u32::MAX;

pub const NO_OFFSET: i32 = i32::MIN;

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct RawRecord {
    kind: u32,
    size: u32,
    tid: u32,
    tgid: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct RawKernelSample {
    syscall: u64,
    abi: u32,
    reserved: u32,
}

pub fn kernel_syscall(bytes: &[u8]) -> Option<crate::syscalls::SyscallId> {
    use crate::syscalls::{Abi, SyscallId};
    let (header, _) = RawRecord::ref_from_prefix(bytes).ok()?;
    match header.kind {
        RECORD_PY_STACK => {
            decode(bytes).ok()?;
        }
        RECORD_V8_STACK => {
            decode_v8(bytes).ok()?;
        }
        RECORD_GO_STACK => {
            decode_go(bytes).ok()?;
        }
        _ => return None,
    }
    let size = usize::try_from(header.size).ok()?;
    let (record, _) = RawKernelSample::ref_from_prefix(bytes.get(size..)?).ok()?;
    let mut number = u32::try_from(record.syscall).ok()?;
    let abi = match record.abi {
        0 => Abi::X86_64,
        1 => Abi::X86_32,
        2 => {
            number &= !(1 << 30);
            Abi::X32
        }
        _ => return None,
    };
    (record.reserved == 0).then_some(SyscallId::new(abi, number))
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawPyLayout {
    thread_native_id: u32,
    thread_current_frame: u32,
    cframe_current_frame: u32,
    thread_base_frame: u32,
    thread_running_task: u32,
    thread_holds_gil: u32,
    thread_gil_requested: u32,
    thread_interp: u32,
    interp_ceval_gil: u32,
    gil_locked: u32,
    gil_holder: u32,
    gil_enabled: u32,
    frame_executable: u32,
    frame_previous: u32,
    frame_instruction: u32,
    frame_owner: u32,
    frame_tlbc_index: u32,
    code_qualname: u32,
    code_firstlineno: u32,
    code_linetable: u32,
    code_code_adaptive: u32,
    code_tlbc: u32,
    code_array_size: u32,
    code_array_entries: u32,
    stack_refs: u32,
    owner_entry: u32,
    runtime_interpreters_head: u32,
    interp_next: u32,
    interp_threads_head: u32,
    thread_next: u32,
    frame_function: u32,
    pad: u32,
    runtime: u64,
    ns_dev: u64,
    ns_ino: u64,
}

impl RawPyLayout {
    pub fn of_process(self, pid: u32, runtime: u64) -> Result<Self, String> {
        use std::os::unix::fs::MetadataExt;
        let namespace = std::fs::metadata(format!("/proc/{pid}/ns/pid"))
            .map_err(|error| format!("its pid namespace cannot be read: {error}"))?;
        Ok(Self {
            runtime,
            ns_dev: namespace.dev(),
            ns_ino: namespace.ino(),
            ..self
        })
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct RawPyThread {
    state: u64,
    native: u64,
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
    pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct RawPyStackRecord {
    header: RawRecord,
    state: u64,
    running_task: u64,
    frames: u32,
    end: u8,
    gil: u8,
    pad: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawV8Layout {
    fp_function: i32,
    fp_marker: i32,
    fp_bytecode_array: i32,
    fp_bytecode_offset: i32,
    heap_object_tag_mask: u32,
    heap_object_tag: u32,
    smi_tag_mask: u32,
    smi_tag: u32,
    object_map: u32,
    map_instance_type: u32,
    first_function_type: u32,
    last_function_type: u32,
    shared_type: u32,
    script_type: u32,
    function_shared: u32,
    shared_script: u32,
    shared_literal_id: u32,
    script_id: u32,
    isolate_place: u32,
    isolate_pad: u32,
    isolate_offset: i64,
    isolate_slot: u64,
}

const V8_ISOLATE_UNPLACED: u32 = 0;
const V8_ISOLATE_OFFSET: u32 = 1;
const V8_ISOLATE_SLOT: u32 = 2;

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
            crate::ThreadLocal::Dynamic(_) => {
                return Err(
                    "the module keeps the current isolate in its dynamic block of \
                            thread-local storage, which the walker does not read",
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
struct RawV8StackRecord {
    header: RawRecord,
    frames: u32,
    end: u8,
    isolate_read: u8,
    pad: [u8; 2],
    isolate: u64,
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
        0 => V8End::Complete,
        1 => V8End::Bounded,
        2 => V8End::Unreadable,
        3 => V8End::NoLayout,
        _ => return Err(Malformed),
    };
    let isolate = match record.isolate_read {
        0 => V8Isolate::NotRead,
        1 => V8Isolate::Read(record.isolate),
        2 => V8Isolate::Unreadable,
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
    g_m: u32,
    g_stack_lo: u32,
    g_stack_hi: u32,
    sched_sp: u32,
    sched_pc: u32,
    sched_bp: u32,
    m_g0: u32,
    m_gsignal: u32,
    m_curg: u32,
    tls_place: u32,
    tls_offset: i64,
    tls_slot: u64,
}

const GO_TLS_UNPLACED: u32 = 0;
const GO_TLS_OFFSET: u32 = 1;
const GO_TLS_SLOT: u32 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct RawGoStackRecord {
    header: RawRecord,
    sched_pc: u64,
    sp_ret: u64,
    frames: u32,
    end: u8,
    pad: [u8; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoEnd {
    Complete,
    Bounded,
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoStack<'a> {
    pub sched_pc: u64,
    pub sp_ret: u64,
    pub end: GoEnd,
    pub pcs: &'a [u64],
}

pub fn is_go(bytes: &[u8]) -> bool {
    RawRecord::ref_from_prefix(bytes).is_ok_and(|(record, _)| record.kind == RECORD_GO_STACK)
}

pub fn decode_go(bytes: &[u8]) -> Result<GoStack<'_>, Malformed> {
    let (record, rest) = RawGoStackRecord::ref_from_prefix(bytes).map_err(|_| Malformed)?;
    let size = usize::try_from(record.header.size).map_err(|_| Malformed)?;
    if record.header.kind != RECORD_GO_STACK || size > bytes.len() {
        return Err(Malformed);
    }
    let count = usize::try_from(record.frames).map_err(|_| Malformed)?;
    let pcs_bytes = count
        .checked_mul(size_of::<u64>())
        .filter(|bytes| size_of::<RawGoStackRecord>() + bytes == size)
        .ok_or(Malformed)?;
    let pcs =
        <[u64]>::ref_from_bytes(rest.get(..pcs_bytes).ok_or(Malformed)?).map_err(|_| Malformed)?;
    let end = match record.end {
        0 => GoEnd::Complete,
        1 => GoEnd::Bounded,
        2 => GoEnd::Unreadable,
        _ => return Err(Malformed),
    };
    Ok(GoStack {
        sched_pc: record.sched_pc,
        sp_ret: record.sp_ret,
        end,
        pcs,
    })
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
        crate::ThreadLocal::Dynamic(_) => {
            return Err("runtime.tlsg uses dynamic TLS, which the walker does not read");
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
        m_g0: offset(layout.m_g0)?,
        m_gsignal: offset(layout.m_gsignal)?,
        m_curg: offset(layout.m_curg)?,
        tls_place,
        tls_offset,
        tls_slot,
    })
}

pub(crate) fn stitch_go_stack<M: crate::unwind::Modules + ?Sized>(
    modules: &M,
    frames: &mut Vec<crate::unwind::sample::SampledFrame>,
    end: crate::unwind::sample::StackEnd,
    bytes: &[u8],
    limit: usize,
) -> crate::unwind::sample::StackEnd {
    use crate::capture::records::Truncation;
    use crate::unwind::sample::{SampledFrame, StackEnd};
    use crate::{CodeRole, VirtualAddress};

    if !matches!(end, StackEnd::Truncated(Truncation::StackSwitch, _)) || !is_go(bytes) {
        return end;
    }
    let Ok(go) = decode_go(bytes) else {
        return end;
    };
    let Some(last) = frames.last() else {
        return end;
    };
    let Some((module_index, image_address)) = modules.module_at(last.address) else {
        return end;
    };
    let Some(location) = modules.module(module_index).image.symbolize(image_address) else {
        return end;
    };

    let name = location
        .name
        .strip_suffix(".abi0")
        .unwrap_or(&location.name);
    let lead: [u64; 2] = match name {
        "runtime.asmcgocall" | "runtime.systemstack" => [go.sp_ret, 0],
        "runtime.mcall" | "gogo" | "runtime.gogo" => [go.sched_pc, 0],
        "runtime.morestack" | "runtime.morestack_noctxt" => [go.sched_pc, go.sp_ret],
        _ => return end,
    };

    let mut appended = 0_usize;
    let mut last_module = last.module;
    for pc in lead
        .into_iter()
        .chain(go.pcs.iter().copied())
        .filter(|&pc| pc != 0)
    {
        if frames.len() >= limit {
            return StackEnd::Truncated(Truncation::DepthLimit, None);
        }
        let address = VirtualAddress::new(pc.wrapping_sub(1));
        let found = modules.module_at(address);
        let module = found.map(|(index, _)| index);
        let role = found.map_or(CodeRole::Ordinary, |(index, at)| {
            modules.module(index).image.code_role(at)
        });
        frames.push(SampledFrame {
            address,
            module,
            role,
            frame_pointer: None,
            cfa: None,
        });
        appended += 1;
        last_module = module;
        if role == CodeRole::Outermost {
            return StackEnd::Complete;
        }
    }

    if appended == 0 {
        return if matches!(
            name,
            "runtime.asmcgocall"
                | "runtime.mcall"
                | "runtime.systemstack"
                | "gogo"
                | "runtime.gogo"
                | "runtime.morestack"
                | "runtime.morestack_noctxt"
        ) && go.end == GoEnd::Complete
            && go.sched_pc == 0
            && go.sp_ret == 0
        {
            StackEnd::Complete
        } else {
            end
        };
    }

    match go.end {
        GoEnd::Complete => StackEnd::Complete,
        GoEnd::Bounded => StackEnd::Truncated(Truncation::DepthLimit, None),
        GoEnd::Unreadable => StackEnd::Truncated(Truncation::ChainEnded, last_module),
    }
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
struct RawShareConfig {
    threshold: u64,
    boundary: u64,
    guard: u64,
    enabled: u32,
    pad: u32,
}

type Bytes<const N: usize> = [u8; N];
const LAYOUT_BYTES: usize = size_of::<RawPyLayout>();
const V8_LAYOUT_BYTES: usize = size_of::<RawV8Layout>();
const GO_LAYOUT_BYTES: usize = size_of::<RawGoLayout>();
const THREAD_BYTES: usize = size_of::<RawPyThread>();
const SHARE_BYTES: usize = size_of::<RawShareConfig>();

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
#[error("the BPF engine wrote a malformed record of Python frames")]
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
        0 => StackEnd::Complete,
        1 => StackEnd::Bounded,
        2 => StackEnd::Unreadable,
        3 => StackEnd::NoLayout,
        4 => StackEnd::NoThread,
        5 => StackEnd::Stale,
        6 => StackEnd::BeforeBase,
        _ => return Err(Malformed),
    };

    let gil = match record.gil {
        0 => Gil::Unknown,
        1 => Gil::Held,
        2 => Gil::Waiting,
        3 => Gil::Released,
        4 => Gil::Off,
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

#[derive(Debug, thiserror::Error)]
pub enum SamplerError {
    #[error("{0}")]
    Unavailable(String),

    #[error("loading the BPF program for Python stacks failed: {0}")]
    Load(String),

    #[error(transparent)]
    Events(#[from] perf::OpenError),

    #[error("attaching the BPF program for Python stacks to the perf events failed: {0}")]
    Attach(#[source] std::io::Error),
}

fn load_error(error: impl std::fmt::Display) -> SamplerError {
    SamplerError::Load(error.to_string())
}

/// Linux `PROC_PID_INIT_INO`: the fixed inode number of the initial PID namespace in `nsfs`.
const INITIAL_PID_NAMESPACE: u64 = 0xefff_fffc;

fn initial_pid_namespace(namespace: &std::fs::File) -> std::io::Result<bool> {
    let filesystem = nix::sys::statfs::fstatfs(namespace).map_err(std::io::Error::from)?;
    Ok(filesystem.filesystem_type() == nix::sys::statfs::NSFS_MAGIC
        && namespace.metadata()?.ino() == INITIAL_PID_NAMESPACE)
}

/// Verifies the recorder runs in the initial PID namespace so `bpf_get_current_pid_tgid` IDs
/// match the PIDs/TIDs userspace writes into BPF maps.
pub fn check_namespace() -> Result<(), SamplerError> {
    let observed = std::fs::File::open("/proc/self/ns/pid")
        .and_then(|namespace| initial_pid_namespace(&namespace));
    match observed {
        Ok(true) => Ok(()),
        Ok(false) => Err(SamplerError::Unavailable("walking Python and JavaScript frames with BPF requires the recorder in the initial PID namespace; run it on the host, or record with --snapshots 10ms".into())),
        Err(error) => Err(SamplerError::Unavailable(format!("cannot prove the recorder uses the initial PID namespace, which walking Python and JavaScript frames with BPF requires: {error}; record with --snapshots 10ms"))),
    }
}

#[must_use]
pub fn unwalkable() -> Option<String> {
    if let Err(error) = check_namespace() {
        return Some(error.to_string());
    }

    super::super::syscalls::bpf::Probe::read()
        .lacks_privileges()
        .map(|missing| {
            let setcap = super::super::syscalls::bpf::setcap_command();
            format!(
                "this process {missing}, which naming them needs; run `{setcap}` or record with \
                 --snapshots 10ms to read them as the program runs"
            )
        })
}

pub struct PythonLayouts(HashMap<MapData, u32, Bytes<LAYOUT_BYTES>>);

impl PythonLayouts {
    pub fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let map = ebpf
            .take_map("LAYOUTS")
            .ok_or_else(|| load_error("the program has no LAYOUTS map"))?;
        Ok(Self(HashMap::try_from(map).map_err(load_error)?))
    }

    pub fn set(&mut self, tgid: u32, layout: &RawPyLayout) -> Result<(), SamplerError> {
        let mut value = [0; LAYOUT_BYTES];
        value.copy_from_slice(layout.as_bytes());
        self.0.insert(tgid, value, 0).map_err(load_error)
    }

    pub fn forget(&mut self, tgid: u32) {
        let _ = self.0.remove(&tgid);
    }
}

pub struct V8Layouts(HashMap<MapData, u32, Bytes<V8_LAYOUT_BYTES>>);

impl V8Layouts {
    pub fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let map = ebpf
            .take_map("V8_LAYOUTS")
            .ok_or_else(|| load_error("the program has no V8_LAYOUTS map"))?;
        Ok(Self(HashMap::try_from(map).map_err(load_error)?))
    }

    pub fn set(&mut self, tgid: u32, layout: &RawV8Layout) -> Result<(), SamplerError> {
        let mut value = [0; V8_LAYOUT_BYTES];
        value.copy_from_slice(layout.as_bytes());
        self.0.insert(tgid, value, 0).map_err(load_error)
    }

    pub fn forget(&mut self, tgid: u32) {
        let _ = self.0.remove(&tgid);
    }
}

pub struct GoLayouts(HashMap<MapData, u32, Bytes<GO_LAYOUT_BYTES>>);

impl GoLayouts {
    pub fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let map = ebpf
            .take_map("GO_LAYOUTS")
            .ok_or_else(|| load_error("the program has no GO_LAYOUTS map"))?;
        Ok(Self(HashMap::try_from(map).map_err(load_error)?))
    }

    pub fn set(&mut self, tgid: u32, layout: &RawGoLayout) -> Result<(), SamplerError> {
        let mut value = [0; GO_LAYOUT_BYTES];
        value.copy_from_slice(layout.as_bytes());
        self.0.insert(tgid, value, 0).map_err(load_error)
    }

    pub fn forget(&mut self, tgid: u32) {
        let _ = self.0.remove(&tgid);
    }
}

fn object(kernel: bool) -> Result<Ebpf, SamplerError> {
    let cpus = aya::util::nr_cpus().map_err(|(_, error)| load_error(error))?;
    EbpfLoader::new()
        .override_global("KERNEL_SAMPLES", &u32::from(kernel), true)
        .override_global("loop_helper", &super::loop_helper(), true)
        .map_max_entries("OUTPUT", u32::try_from(cpus).unwrap_or(u32::MAX))
        .load(OBJECT)
        .map_err(load_error)
}

fn loaded_program(ebpf: &mut Ebpf) -> Result<&mut PerfEvent, SamplerError> {
    let program: &mut PerfEvent = ebpf
        .program_mut("python_sample")
        .ok_or_else(|| load_error("the object has no python_sample program"))?
        .try_into()
        .map_err(load_error)?;
    program.load().map_err(load_error)?;
    Ok(program)
}

pub fn verified_instructions(kernel: bool) -> Result<u64, SamplerError> {
    let mut ebpf = object(kernel)?;
    let program = loaded_program(&mut ebpf)?;
    let fd = program.fd().map_err(load_error)?;
    super::super::syscalls::bpf::fdinfo(fd.as_fd(), "verified_insns:")
        .ok_or_else(|| load_error("the kernel reports no verified_insns"))
}

pub fn verified_thin_instructions() -> Result<u64, SamplerError> {
    let mut ebpf = object(false)?;
    let program: &mut PerfEvent = ebpf
        .program_mut("thin_sample")
        .ok_or_else(|| load_error("the object has no thin_sample program"))?
        .try_into()
        .map_err(load_error)?;
    program.load().map_err(load_error)?;
    let fd = program.fd().map_err(load_error)?;
    super::super::syscalls::bpf::fdinfo(fd.as_fd(), "verified_insns:")
        .ok_or_else(|| load_error("the kernel reports no verified_insns"))
}

/// Controls in-kernel probabilistic sample thinning across two alternating 1-bit epochs.
///
/// Rotating `boundary` ahead by a `guard` window lets userspace read exact per-epoch
/// `raised`/`kept` counts without racing against in-flight `perf_event` NMIs.
pub struct Thin {
    _ebpf: Option<Ebpf>,
    maps: ThinMaps,
    state: RawShareConfig,
}

struct ThinMaps {
    share: Array<MapData, Bytes<SHARE_BYTES>>,
    counts: PerCpuArray<MapData, u64>,
}

impl std::fmt::Debug for Thin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Thin").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Epoch(u32);

impl Epoch {
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0 ^ 1)
    }

    #[must_use]
    pub const fn odd(self) -> bool {
        self.0 == 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Shared {
    pub raised: u64,
    pub kept: u64,
}

impl Thin {
    pub fn unavailable() -> Option<String> {
        super::super::syscalls::bpf::Probe::read()
            .lacks_privileges()
            .map(|missing| {
                let setcap = super::super::syscalls::bpf::setcap_command();
                format!(
                    "keeping a share of samples needs CAP_BPF and CAP_PERFMON, and this process \
                     {missing}.\n  \
                     Grant capabilities once:\n    \
                     {setcap}\n  \
                     Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON."
                )
            })
    }

    pub fn load(events: &perf::Events) -> Result<Self, SamplerError> {
        if let Some(why) = Self::unavailable() {
            return Err(SamplerError::Unavailable(why));
        }

        let mut ebpf = object(false)?;
        let program: &mut PerfEvent = ebpf
            .program_mut("thin_sample")
            .ok_or_else(|| load_error("the object has no thin_sample program"))?
            .try_into()
            .map_err(load_error)?;
        program.load().map_err(load_error)?;
        events
            .run_program(program.fd().map_err(load_error)?.as_fd())
            .map_err(SamplerError::Attach)?;
        let maps = ThinMaps::take(&mut ebpf)?;

        Ok(Self {
            _ebpf: Some(ebpf),
            maps,
            state: RawShareConfig::default(),
        })
    }

    fn write_state(&mut self) -> Result<(), SamplerError> {
        let mut raw = [0; SHARE_BYTES];
        raw.copy_from_slice(self.state.as_bytes());
        self.maps.share.set(0, raw, 0).map_err(load_error)
    }

    pub fn keep(&mut self, share: f64) -> Result<(), SamplerError> {
        debug_assert!(share > 0.0 && share <= 1.0, "a share of {share}");
        self.state.threshold = u64::from(threshold(share));
        self.state.enabled = 1;
        self.write_state()
    }

    pub fn close(&mut self, epoch: Epoch, boundary: u64, guard: u64) -> Result<(), SamplerError> {
        let next = u64::from(epoch.next().0);
        self.state.guard = guard;
        self.state.boundary = (boundary & !1) | next;
        self.state.enabled = 1;
        self.write_state()
    }

    pub fn shared(&self, epoch: Epoch) -> Result<Shared, SamplerError> {
        let sum = |index: u32| {
            self.maps
                .counts
                .get(&(epoch.0 * 2 + index), 0)
                .map(|cpus| cpus.iter().copied().sum())
                .map_err(load_error)
        };
        Ok(Shared {
            raised: sum(0)?,
            kept: sum(1)?,
        })
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a share scaled to the range of a u32"
)]
fn threshold(share: f64) -> u32 {
    if share >= 1.0 {
        return 0;
    }

    ((share * 4_294_967_296.0).round() as u64).clamp(1, u64::from(u32::MAX)) as u32
}

impl ThinMaps {
    fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let mut take = |name: &str| {
            ebpf.take_map(name)
                .ok_or_else(|| load_error(format!("the program has no {name} map")))
        };

        Ok(Self {
            share: Array::try_from(take("SHARE")?).map_err(load_error)?,
            counts: PerCpuArray::try_from(take("SHARED")?).map_err(load_error)?,
        })
    }
}

pub struct Sampler {
    _ebpf: Ebpf,
    thin: Option<ThinMaps>,
    layouts: PythonLayouts,
    v8_layouts: V8Layouts,
    go_layouts: GoLayouts,
    threads: HashMap<MapData, u32, Bytes<THREAD_BYTES>>,
    lost: PerCpuArray<MapData, u64>,

    _outputs: Vec<perf::Output>,

    known: BTreeMap<u32, BTreeSet<u32>>,
}

impl std::fmt::Debug for Sampler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sampler")
            .field("known", &self.known)
            .finish_non_exhaustive()
    }
}

impl Sampler {
    pub fn load(events: &perf::Events, kernel: bool) -> Result<(Self, Vec<u64>), SamplerError> {
        check_namespace()?;
        let probe = super::super::syscalls::bpf::Probe::read();
        if let Some(missing) = probe.lacks_privileges() {
            let setcap = super::super::syscalls::bpf::setcap_command();
            if kernel {
                return Err(SamplerError::Unavailable(format!(
                    "--kernel-stacks needs CAP_BPF and CAP_PERFMON, and this process {missing}.\n  \
                     Grant capabilities once:\n    \
                     {setcap}\n  \
                     Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON."
                )));
            }
            return Err(SamplerError::Unavailable(format!(
                "walking Python and JavaScript frames with BPF needs CAP_BPF and CAP_PERFMON, \
                 and this process {missing}.\n  \
                 Grant capabilities once:\n    \
                 {setcap}\n  \
                 Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON, or pass \
                 --snapshots 10ms to read frames without privilege."
            )));
        }

        let mut ebpf = object(kernel)?;
        let outputs = events.outputs()?;

        {
            let Some(Map::PerfEventArray(array)) = ebpf.map("OUTPUT") else {
                return Err(load_error("the program has no OUTPUT array"));
            };

            for output in &outputs {
                perf::sys::set_output_slot(array.fd().as_fd(), output.cpu, &output.fd)
                    .map_err(SamplerError::Attach)?;
            }
        }

        let program = loaded_program(&mut ebpf)?;
        events
            .run_program(program.fd().map_err(load_error)?.as_fd())
            .map_err(SamplerError::Attach)?;

        let mut take = |name: &str| {
            ebpf.take_map(name)
                .ok_or_else(|| load_error(format!("the program has no {name} map")))
        };

        let layouts = PythonLayouts(HashMap::try_from(take("LAYOUTS")?).map_err(load_error)?);
        let v8_layouts = V8Layouts(HashMap::try_from(take("V8_LAYOUTS")?).map_err(load_error)?);
        let go_layouts = GoLayouts(HashMap::try_from(take("GO_LAYOUTS")?).map_err(load_error)?);
        let threads = HashMap::try_from(take("THREADS")?).map_err(load_error)?;
        let lost = PerCpuArray::try_from(take("LOST")?).map_err(load_error)?;
        let thin = Some(ThinMaps::take(&mut ebpf)?);
        let ids = outputs.iter().map(|output| output.id).collect();
        record!("python sampler: attached, {} outputs", outputs.len());

        Ok((
            Self {
                _ebpf: ebpf,
                thin,
                layouts,
                v8_layouts,
                go_layouts,
                threads,
                lost,
                _outputs: outputs,
                known: BTreeMap::new(),
            },
            ids,
        ))
    }

    pub fn thin(&mut self) -> Option<Thin> {
        self.thin.take().map(|maps| Thin {
            _ebpf: None,
            maps,
            state: RawShareConfig::default(),
        })
    }

    pub fn set_layout(&mut self, tgid: u32, layout: &RawPyLayout) -> Result<(), SamplerError> {
        self.layouts.set(tgid, layout)
    }

    pub fn set_v8_layout(&mut self, tgid: u32, layout: &RawV8Layout) -> Result<(), SamplerError> {
        self.v8_layouts.set(tgid, layout)
    }

    pub fn set_go_layout(&mut self, tgid: u32, layout: &RawGoLayout) -> Result<(), SamplerError> {
        self.go_layouts.set(tgid, layout)
    }

    pub fn set_threads(
        &mut self,
        tgid: u32,
        threads: &[(u32, u64, u64)],
    ) -> Result<(), SamplerError> {
        let now: BTreeSet<u32> = threads.iter().map(|&(tid, _, _)| tid).collect();
        let before = self.known.insert(tgid, now.clone()).unwrap_or_default();
        for gone in before.difference(&now) {
            let _ = self.threads.remove(gone);
        }

        for &(tid, state, native) in threads {
            let mut value = [0; THREAD_BYTES];
            value.copy_from_slice(RawPyThread { state, native }.as_bytes());
            self.threads.insert(tid, value, 0).map_err(load_error)?;
        }

        Ok(())
    }

    pub fn forget(&mut self, tgid: u32) {
        for tid in self.known.remove(&tgid).unwrap_or_default() {
            let _ = self.threads.remove(&tid);
        }

        self.layouts.forget(tgid);
        self.v8_layouts.forget(tgid);
        self.go_layouts.forget(tgid);
    }

    pub fn lost(&self) -> Result<u64, SamplerError> {
        self.lost
            .get(&0, 0)
            .map(|counts| counts.iter().copied().sum())
            .map_err(load_error)
    }
}

#[cfg(test)]
#[path = "sampler_tests.rs"]
mod tests;
