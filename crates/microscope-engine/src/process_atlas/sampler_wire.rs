//! OS-neutral wire layouts and decoders for in-kernel/userspace interpreted and
//! Go stack snapshots (Python, V8, and Go).

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use microscope_lang_node::{Constant as V8Constant, Field as V8Field, V8Layout};
use microscope_lang_python::{Constant, Field, PythonLayout};

pub(crate) const RECORD_PY_STACK: u32 = 9;
pub(crate) const RECORD_V8_STACK: u32 = 10;
pub(crate) const RECORD_GO_STACK: u32 = 12;
pub(crate) const ABSENT: u32 = u32::MAX;

pub const NO_OFFSET: i32 = i32::MIN;

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawRecord {
    pub(crate) kind: u32,
    pub(crate) size: u32,
    pub(crate) tid: u32,
    pub(crate) tgid: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawKernelSample {
    pub(crate) syscall: u64,
    pub(crate) abi: u32,
    pub(crate) reserved: u32,
}

#[must_use]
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

const V8_ISOLATE_UNPLACED: u32 = 0;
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
    pub(crate) g_m: u32,
    pub(crate) g_stack_lo: u32,
    pub(crate) g_stack_hi: u32,
    pub(crate) sched_sp: u32,
    pub(crate) sched_pc: u32,
    pub(crate) sched_bp: u32,
    pub(crate) m_g0: u32,
    pub(crate) m_gsignal: u32,
    pub(crate) m_curg: u32,
    pub(crate) tls_place: u32,
    pub(crate) tls_offset: i64,
    pub(crate) tls_slot: u64,
}

const GO_TLS_UNPLACED: u32 = 0;
const GO_TLS_OFFSET: u32 = 1;
const GO_TLS_SLOT: u32 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub(crate) struct RawGoStackRecord {
    pub(crate) header: RawRecord,
    pub(crate) sched_pc: u64,
    pub(crate) sp_ret: u64,
    pub(crate) frames: u32,
    pub(crate) end: u8,
    pub(crate) pad: [u8; 3],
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

#[must_use]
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
