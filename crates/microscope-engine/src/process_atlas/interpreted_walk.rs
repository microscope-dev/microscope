//! OS-neutral zero-unsafe userspace stack walker for CPython, V8, and Go.
//!
//! Produces exact `sampler_wire` binary records consumed by
//! `profiler/record::Processor` and `profiler/interpreted.rs`. Used by
//! non-eBPF sampling backends (macOS Mach suspend-and-copy, and future
//! Windows/BSD backends) so 100% of frame naming, GIL attribution, and stack
//! splicing is shared across all operating systems.

use std::sync::Arc;

use zerocopy::{FromZeros as _, IntoBytes as _};

use super::memory::LiveStop;
use super::sampler_wire::{
    self as sampler, ABSENT, GO_TLS_OFFSET, GO_TLS_SLOT, GO_VDSO_FRAME, NO_OFFSET,
    PY_END_BEFORE_BASE, PY_END_BOUNDED, PY_END_COMPLETE, PY_END_NO_THREAD, PY_END_UNREADABLE,
    PY_FRAMES, PY_GIL_HELD, PY_GIL_OFF, PY_GIL_RELEASED, PY_GIL_UNKNOWN, PY_GIL_WAITING, PY_SEARCH,
    RECORD_GO_STACK, RECORD_PY_STACK, RECORD_V8_STACK, RawGoLayout, RawGoStackRecord, RawPyFrame,
    RawPyLayout, RawPyStackRecord, RawRecord, RawV8Frame, RawV8Layout, RawV8StackRecord,
    V8_END_BOUNDED, V8_END_COMPLETE, V8_END_UNREADABLE, V8_FRAMES, V8_ISOLATE_MACHO_TLV,
    V8_ISOLATE_NOT_READ, V8_ISOLATE_OFFSET, V8_ISOLATE_READ, V8_ISOLATE_SLOT,
    V8_ISOLATE_UNREADABLE, V8_STEPS, V8End,
};
use super::symbols::{
    InterpretedWait, NativeV8, Sampled, is_v8_entry_builtin, v8_unreadable_truncated,
};
use crate::capture::records::Truncation;
use crate::runtime_model::{
    self, InterpretedFrame, InterpretedStacks, InterpretedThread, JitCodeRuntime, RuntimeImage,
    RuntimeModel, SampledCodeFrame,
};
use crate::syscalls::InterpretedCall;
use crate::unwind::UnwindModule;
use crate::unwind::sample::SampledFrame;
use crate::{CodeRole, LoadBias, RecordedFrame, ThreadId, VirtualAddress};

fn write_record_with_frames<
    H: zerocopy::IntoBytes + zerocopy::Immutable,
    F: zerocopy::IntoBytes + zerocopy::Immutable,
>(
    header: &H,
    frames: &[F],
    out: &mut Vec<u8>,
) {
    let total_size = size_of::<H>() + size_of_val(frames);
    out.reserve(total_size);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(frames.as_bytes());
}

fn read_u64(read: &dyn Fn(u64, &mut [u8]) -> bool, addr: u64) -> Option<u64> {
    let mut buf = [0_u8; 8];
    read(addr, &mut buf).then(|| u64::from_le_bytes(buf))
}

fn read_i32(read: &dyn Fn(u64, &mut [u8]) -> bool, addr: u64) -> Option<i32> {
    let mut buf = [0_u8; 4];
    read(addr, &mut buf).then(|| i32::from_le_bytes(buf))
}

fn read_u8(read: &dyn Fn(u64, &mut [u8]) -> bool, addr: u64) -> Option<u8> {
    let mut buf = [0_u8; 1];
    read(addr, &mut buf).then_some(buf[0])
}

fn py_gil(layout: &RawPyLayout, state: u64, read: &dyn Fn(u64, &mut [u8]) -> bool) -> u8 {
    if layout.thread_holds_gil != ABSENT && layout.thread_gil_requested != ABSENT {
        let Some(flag) = read_i32(read, state.wrapping_add(u64::from(layout.thread_holds_gil)))
        else {
            return PY_GIL_UNKNOWN;
        };
        if flag != 0 {
            return PY_GIL_HELD;
        }
        let Some(req) = read_i32(
            read,
            state.wrapping_add(u64::from(layout.thread_gil_requested)),
        ) else {
            return PY_GIL_UNKNOWN;
        };
        return if req != 0 {
            PY_GIL_WAITING
        } else {
            PY_GIL_RELEASED
        };
    }

    if layout.thread_interp == ABSENT
        || layout.interp_ceval_gil == ABSENT
        || layout.gil_locked == ABSENT
        || layout.gil_holder == ABSENT
    {
        return PY_GIL_UNKNOWN;
    }

    let Some(interp) =
        read_u64(read, state.wrapping_add(u64::from(layout.thread_interp))).filter(|&v| v != 0)
    else {
        return PY_GIL_UNKNOWN;
    };
    let Some(gil) = read_u64(
        read,
        interp.wrapping_add(u64::from(layout.interp_ceval_gil)),
    )
    .filter(|&v| v != 0) else {
        return PY_GIL_UNKNOWN;
    };
    if layout.gil_enabled != ABSENT {
        let Some(enabled) = read_i32(read, gil.wrapping_add(u64::from(layout.gil_enabled))) else {
            return PY_GIL_UNKNOWN;
        };
        if enabled == 0 {
            return PY_GIL_OFF;
        }
    }
    let Some(locked) = read_i32(read, gil.wrapping_add(u64::from(layout.gil_locked))) else {
        return PY_GIL_UNKNOWN;
    };
    let Some(holder) = read_u64(read, gil.wrapping_add(u64::from(layout.gil_holder))) else {
        return PY_GIL_UNKNOWN;
    };
    if locked == 1 && holder == state {
        PY_GIL_HELD
    } else {
        PY_GIL_RELEASED
    }
}

fn py_bytecode(
    layout: &RawPyLayout,
    frame: u64,
    code: u64,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> u64 {
    if layout.frame_tlbc_index == ABSENT {
        return code.wrapping_add(u64::from(layout.code_code_adaptive));
    }
    if layout.code_tlbc == ABSENT
        || layout.code_array_size == ABSENT
        || layout.code_array_entries == ABSENT
    {
        return 0;
    }
    let Some(index) = read_i32(read, frame.wrapping_add(u64::from(layout.frame_tlbc_index))) else {
        return 0;
    };
    let Ok(index) = u64::try_from(index) else {
        return 0;
    };
    let Some(copies) =
        read_u64(read, code.wrapping_add(u64::from(layout.code_tlbc))).filter(|&v| v != 0)
    else {
        return 0;
    };
    let Some(count) = read_u64(read, copies.wrapping_add(u64::from(layout.code_array_size))) else {
        return 0;
    };
    if index >= count {
        return 0;
    }
    read_u64(
        read,
        copies
            .wrapping_add(u64::from(layout.code_array_entries))
            .wrapping_add(index.wrapping_mul(8)),
    )
    .unwrap_or(0)
}

const fn py_code(layout: &RawPyLayout, executable: u64) -> u64 {
    if layout.stack_refs == 0 {
        return executable;
    }
    match microscope_lang_python::untag_stack_ref(executable) {
        Some(code) => code,
        None => 0,
    }
}

fn py_find(layout: &RawPyLayout, native: u64, read: &dyn Fn(u64, &mut [u8]) -> bool) -> u64 {
    if native == 0
        || layout.runtime == 0
        || layout.runtime_interpreters_head == ABSENT
        || layout.interp_next == ABSENT
        || layout.interp_threads_head == ABSENT
        || layout.thread_next == ABSENT
    {
        return 0;
    }

    let Some(mut interp) = read_u64(
        read,
        layout
            .runtime
            .wrapping_add(u64::from(layout.runtime_interpreters_head)),
    )
    .filter(|&v| v != 0) else {
        return 0;
    };
    let Some(mut state) = read_u64(
        read,
        interp.wrapping_add(u64::from(layout.interp_threads_head)),
    ) else {
        return 0;
    };

    let mut found = 0_u64;
    for _ in 0..PY_SEARCH {
        if state == 0 {
            let Some(next_interp) =
                read_u64(read, interp.wrapping_add(u64::from(layout.interp_next)))
            else {
                return 0;
            };
            interp = next_interp;
            if interp == 0 {
                return found;
            }
            let Some(head) = read_u64(
                read,
                interp.wrapping_add(u64::from(layout.interp_threads_head)),
            ) else {
                return 0;
            };
            state = head;
            continue;
        }
        let Some(named) = read_u64(read, state.wrapping_add(u64::from(layout.thread_native_id)))
        else {
            return 0;
        };
        if named == native {
            if found != 0 {
                return 0;
            }
            found = state;
        }
        let Some(next) = read_u64(read, state.wrapping_add(u64::from(layout.thread_next))) else {
            return 0;
        };
        state = next;
    }
    0
}

fn py_resolve_state(
    layout: &RawPyLayout,
    native_tid: u64,
    known_state: u64,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> u64 {
    if native_tid == 0 {
        return 0;
    }
    if known_state != 0
        && read_u64(
            read,
            known_state.wrapping_add(u64::from(layout.thread_native_id)),
        ) == Some(native_tid)
    {
        return known_state;
    }
    py_find(layout, native_tid, read)
}

/// Reads one `_PyInterpreterFrame` and returns `(raw_frame, previous_frame)`.
fn py_read_frame(
    layout: &RawPyLayout,
    frame: u64,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> Option<(RawPyFrame, u64)> {
    let executable = read_u64(read, frame.wrapping_add(u64::from(layout.frame_executable)))?;
    let instruction = read_u64(
        read,
        frame.wrapping_add(u64::from(layout.frame_instruction)),
    )?;
    let previous = read_u64(read, frame.wrapping_add(u64::from(layout.frame_previous)))?;
    let owner = read_u8(read, frame.wrapping_add(u64::from(layout.frame_owner)))?;

    let mut raw = RawPyFrame {
        code: 0,
        qualname: 0,
        linetable: 0,
        function: 0,
        offset: NO_OFFSET,
        first_line: 0,
        owner: u32::from(owner),
        pad: 0,
    };

    if u32::from(owner) != layout.owner_entry {
        let code = py_code(layout, executable);
        if code == 0 {
            return None;
        }
        raw.code = code;
        raw.qualname = read_u64(read, code.wrapping_add(u64::from(layout.code_qualname)))?;
        raw.linetable = read_u64(read, code.wrapping_add(u64::from(layout.code_linetable)))?;
        raw.first_line = read_i32(read, code.wrapping_add(u64::from(layout.code_firstlineno)))?;
        if layout.frame_function != ABSENT
            && let Some(func) = read_u64(read, frame.wrapping_add(u64::from(layout.frame_function)))
        {
            raw.function = func;
        }
        let bytecode = py_bytecode(layout, frame, code, read);
        if bytecode != 0 {
            let diff = instruction.wrapping_sub(bytecode).cast_signed();
            if let Ok(off) = i32::try_from(diff)
                && off != NO_OFFSET
            {
                raw.offset = off;
            }
        }
    }

    Some((raw, previous))
}

/// Walks the CPython `_PyInterpreterFrame` chain for one thread and appends an
/// encoded `RawPyStackRecord` + `[RawPyFrame]` payload into `out`.
///
/// Returns the resolved `PyThreadState*` address (for per-thread caching).
pub fn walk_python(
    layout: &RawPyLayout,
    capture_tid: u32,
    pid: u32,
    native_tid: u64,
    known_state: u64,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
    out: &mut Vec<u8>,
) -> u64 {
    out.clear();
    let state = py_resolve_state(layout, native_tid, known_state, read);

    let mut header = RawPyStackRecord {
        header: RawRecord {
            kind: RECORD_PY_STACK,
            size: 0,
            tid: capture_tid,
            tgid: pid,
        },
        state: 0,
        running_task: 0,
        frames: 0,
        end: PY_END_NO_THREAD,
        gil: PY_GIL_UNKNOWN,
        pad: 0,
    };

    let mut frames = Vec::with_capacity(16);

    if state != 0 {
        header.state = state;
        header.gil = py_gil(layout, state, read);
        if layout.thread_running_task != ABSENT
            && let Some(task) = read_u64(
                read,
                state.wrapping_add(u64::from(layout.thread_running_task)),
            )
        {
            header.running_task = task;
        }

        let initial_frame = read_u64(
            read,
            state.wrapping_add(u64::from(layout.thread_current_frame)),
        )
        .and_then(|frame| {
            if layout.cframe_current_frame != ABSENT && frame != 0 {
                read_u64(
                    read,
                    frame.wrapping_add(u64::from(layout.cframe_current_frame)),
                )
            } else {
                Some(frame)
            }
        });
        let base_frame = if layout.thread_base_frame == ABSENT {
            Some(0)
        } else {
            read_u64(
                read,
                state.wrapping_add(u64::from(layout.thread_base_frame)),
            )
        };

        if let (Some(mut frame), Some(base)) = (initial_frame, base_frame) {
            header.end = PY_END_BOUNDED;
            for i in 0..PY_FRAMES {
                if frame == 0 {
                    header.end = if base != 0 && i != 0 {
                        PY_END_BEFORE_BASE
                    } else {
                        PY_END_COMPLETE
                    };
                    break;
                }
                if base != 0 && frame == base {
                    header.end = PY_END_COMPLETE;
                    break;
                }
                let Some((raw, previous)) = py_read_frame(layout, frame, read) else {
                    header.end = PY_END_UNREADABLE;
                    break;
                };
                frames.push(raw);
                frame = previous;
            }
        } else {
            header.end = PY_END_UNREADABLE;
        }
    }

    header.frames = u32::try_from(frames.len()).unwrap_or(0);
    let total_size = size_of::<RawPyStackRecord>() + frames.len() * size_of::<RawPyFrame>();
    header.header.size = u32::try_from(total_size).unwrap_or(0);
    write_record_with_frames(&header, &frames, out);
    state
}

fn read_u16(read: &dyn Fn(u64, &mut [u8]) -> bool, addr: u64) -> Option<u16> {
    let mut buf = [0_u8; 2];
    read(addr, &mut buf).then(|| u16::from_le_bytes(buf))
}

const fn v8_is_heap_object(layout: &RawV8Layout, word: u64) -> bool {
    microscope_lang_node::is_heap_object(
        word,
        layout.heap_object_tag_mask as u64,
        layout.heap_object_tag as u64,
    )
}

fn v8_instance_type(
    layout: &RawV8Layout,
    word: u64,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> Option<u32> {
    let tag = u64::from(layout.heap_object_tag);
    let base = word.wrapping_sub(tag);
    let map = read_u64(read, base.wrapping_add(u64::from(layout.object_map)))?;
    if !v8_is_heap_object(layout, map) {
        return None;
    }
    let ty = read_u16(
        read,
        map.wrapping_sub(tag)
            .wrapping_add(u64::from(layout.map_instance_type)),
    )?;
    Some(u32::from(ty))
}

fn v8_resolve_isolate(
    layout: &RawV8Layout,
    tsd_base: u64,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> (u8, u64) {
    match layout.isolate_place {
        V8_ISOLATE_OFFSET | V8_ISOLATE_SLOT => {
            if tsd_base == 0 {
                return (V8_ISOLATE_UNREADABLE, 0);
            }
            let offset = if layout.isolate_place == V8_ISOLATE_SLOT {
                // The slot is zero until the dynamic linker fills it.
                let Some(raw) = read_u64(read, layout.isolate_slot).filter(|&raw| raw != 0) else {
                    return (V8_ISOLATE_UNREADABLE, 0);
                };
                raw.cast_signed()
            } else {
                layout.isolate_offset
            };
            read_u64(read, tsd_base.wrapping_add_signed(offset))
                .map_or((V8_ISOLATE_UNREADABLE, 0), |iso| (V8_ISOLATE_READ, iso))
        }
        V8_ISOLATE_MACHO_TLV => {
            let Ok(var_addr) = crate::debug_info::macho::resolve_macho_tlv(
                crate::backend::HOST_TARGET.architecture,
                layout.isolate_slot,
                tsd_base,
                |va, buf| read(va, buf),
            ) else {
                return (V8_ISOLATE_UNREADABLE, 0);
            };
            read_u64(read, var_addr)
                .map_or((V8_ISOLATE_UNREADABLE, 0), |iso| (V8_ISOLATE_READ, iso))
        }
        _ => (V8_ISOLATE_NOT_READ, 0),
    }
}

/// Per-thread register and identity inputs for [`walk_v8`].
#[derive(Debug, Clone, Copy)]
pub struct V8WalkThread {
    pub capture_tid: u32,
    pub pid: u32,
    pub fp: u64,
    pub pc: u64,
    pub tsd_base: u64,
}

/// Validates and reads a single JS frame at `(fp, pc)`, mirroring `v8_frame` in `v8.bpf.h`.
fn v8_read_frame(
    layout: &RawV8Layout,
    fp: u64,
    pc: u64,
    at_instruction: bool,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> Option<RawV8Frame> {
    let tag = u64::from(layout.heap_object_tag);
    let marker = read_u64(read, fp.wrapping_add_signed(i64::from(layout.fp_marker)))?;
    if !v8_is_heap_object(layout, marker) {
        return None;
    }
    let function = read_u64(read, fp.wrapping_add_signed(i64::from(layout.fp_function)))?;
    if !v8_is_heap_object(layout, function) {
        return None;
    }
    let ftype = v8_instance_type(layout, function, read)?;
    if !(layout.first_function_type..=layout.last_function_type).contains(&ftype) {
        return None;
    }
    let shared = read_u64(
        read,
        function
            .wrapping_sub(tag)
            .wrapping_add(u64::from(layout.function_shared)),
    )?;
    if !v8_is_heap_object(layout, shared)
        || v8_instance_type(layout, shared, read) != Some(layout.shared_type)
    {
        return None;
    }

    let shared_base = shared.wrapping_sub(tag);
    let literal_id = read_i32(
        read,
        shared_base.wrapping_add(u64::from(layout.shared_literal_id)),
    )
    .unwrap_or(-1);
    let (script, script_id) = read_u64(
        read,
        shared_base.wrapping_add(u64::from(layout.shared_script)),
    )
    .filter(|&s| {
        v8_is_heap_object(layout, s)
            && v8_instance_type(layout, s, read) == Some(layout.script_type)
    })
    .map_or((0, 0), |s| {
        let sid = read_u64(
            read,
            s.wrapping_sub(tag)
                .wrapping_add(u64::from(layout.script_id)),
        )
        .unwrap_or(0);
        (s, sid)
    });
    let bytecode = read_u64(
        read,
        fp.wrapping_add_signed(i64::from(layout.fp_bytecode_array)),
    )
    .unwrap_or(0);
    let bytecode_offset = read_u64(
        read,
        fp.wrapping_add_signed(i64::from(layout.fp_bytecode_offset)),
    )
    .unwrap_or(0);

    Some(RawV8Frame {
        fp,
        pc,
        function,
        shared,
        script,
        script_id,
        bytecode,
        bytecode_offset,
        literal_id,
        at_instruction: u32::from(at_instruction),
    })
}

/// Walks the V8 frame-pointer chain for one thread and appends an encoded
/// `RawV8StackRecord` + `[RawV8Frame]` payload into `out`.
pub fn walk_v8(
    layout: &RawV8Layout,
    thread: V8WalkThread,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
    out: &mut Vec<u8>,
) {
    out.clear();
    let (mut fp, mut pc) = (thread.fp, thread.pc);
    let (isolate_read, isolate) = v8_resolve_isolate(layout, thread.tsd_base, read);
    let mut header = RawV8StackRecord {
        header: RawRecord {
            kind: RECORD_V8_STACK,
            size: 0,
            tid: thread.capture_tid,
            tgid: thread.pid,
        },
        frames: 0,
        end: V8_END_BOUNDED,
        isolate_read,
        pad: [0; 2],
        isolate,
    };

    let mut frames = Vec::with_capacity(16);

    for step in 0..V8_STEPS {
        if fp == 0 {
            header.end = V8_END_COMPLETE;
            break;
        }
        if frames.len() >= V8_FRAMES {
            break;
        }

        if let Some(frame) = v8_read_frame(layout, fp, pc, step == 0, read) {
            frames.push(frame);
        }

        let (Some(caller_fp), Some(caller_pc)) =
            (read_u64(read, fp), read_u64(read, fp.wrapping_add(8)))
        else {
            header.end = V8_END_UNREADABLE;
            break;
        };
        if caller_fp != 0 && caller_fp <= fp {
            header.end = V8_END_UNREADABLE;
            break;
        }
        fp = caller_fp;
        pc = caller_pc;
    }

    header.frames = u32::try_from(frames.len()).unwrap_or(0);
    let total_size = size_of::<RawV8StackRecord>() + frames.len() * size_of::<RawV8Frame>();
    header.header.size = u32::try_from(total_size).unwrap_or(0);
    write_record_with_frames(&header, &frames, out);
}

/// Per-thread inputs for [`read_go_stacks`].
#[derive(Debug, Clone, Copy)]
pub struct GoThreadAt {
    pub capture_tid: u32,
    pub pid: u32,
    pub sp: u64,
    pub tsd_base: u64,
}

/// Records which stacks a Go thread runs on, and copies up to `limit` bytes of its
/// goroutine's if the thread is off it. Mirrors `go_stacks` in `go.bpf.h`.
pub fn read_go_stacks(
    layout: &RawGoLayout,
    thread: GoThreadAt,
    limit: usize,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
    out: &mut Vec<u8>,
) {
    let mut record = RawGoStackRecord::new_zeroed();
    record.header.kind = RECORD_GO_STACK;
    record.header.tid = thread.capture_tid;
    record.header.tgid = thread.pid;
    record.read = u32::from(read_go_record(layout, thread, read, &mut record).is_some());

    let header = size_of::<RawGoStackRecord>();
    out.clear();
    out.resize(header, 0);
    let on_goroutine = (record.lo..record.hi).contains(&thread.sp);
    if record.read != 0 && record.curg != 0 && !on_goroutine {
        copy_goroutine(&mut record, limit, read, out);
    }
    record.header.size = u32::try_from(out.len()).unwrap_or(0);
    if let Some(slot) = out.get_mut(..header) {
        slot.copy_from_slice(record.as_bytes());
    }
}

/// Reads the words at `offsets` from `base`, which are of one struct, in one read if they
/// are close: the thread is stopped meanwhile.
fn read_fields<const N: usize>(
    read: &dyn Fn(u64, &mut [u8]) -> bool,
    base: u64,
    offsets: [u32; N],
) -> Option<[u64; N]> {
    let mut near = [0_u8; 1024];
    let first = offsets.iter().copied().min()?;
    let last = usize::try_from(offsets.iter().copied().max()? - first).ok()?;
    let mut words = [0; N];
    if let Some(bytes) = near.get_mut(..last + 8) {
        if !read(base.wrapping_add(u64::from(first)), bytes) {
            return None;
        }
        for (word, offset) in words.iter_mut().zip(offsets) {
            let at = usize::try_from(offset - first).ok()?;
            *word = u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?);
        }
    } else {
        for (word, offset) in words.iter_mut().zip(offsets) {
            *word = read_u64(read, base.wrapping_add(u64::from(offset)))?;
        }
    }
    Some(words)
}

/// What is read of a `g`.
#[derive(Clone, Copy)]
struct GoFields {
    m: u64,
    stack: (u64, u64),
    sched_sp: u64,
    sched_pc: u64,
    sched_bp: u64,
    sched_lr: u64,
}

fn read_g(layout: &RawGoLayout, g: u64, read: &dyn Fn(u64, &mut [u8]) -> bool) -> Option<GoFields> {
    // Zero stands for a register the architecture lacks.
    let lr_at = if layout.sched_lr == 0 {
        layout.sched_sp
    } else {
        layout.sched_lr
    };
    let [m, stack_lo, stack_hi, sp, pc, bp, lr] = read_fields(
        read,
        g,
        [
            layout.g_m,
            layout.g_stack_lo,
            layout.g_stack_hi,
            layout.sched_sp,
            layout.sched_pc,
            layout.sched_bp,
            lr_at,
        ],
    )?;
    Some(GoFields {
        m,
        stack: (stack_lo, stack_hi),
        sched_sp: sp,
        sched_pc: pc,
        sched_bp: bp,
        sched_lr: if layout.sched_lr == 0 { 0 } else { lr },
    })
}

fn read_go_record(
    layout: &RawGoLayout,
    thread: GoThreadAt,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
    go: &mut RawGoStackRecord,
) -> Option<()> {
    let offset = match layout.tls_place {
        GO_TLS_OFFSET => layout.tls_offset,
        GO_TLS_SLOT => read_u64(read, layout.tls_slot)?.cast_signed(),
        _ => return None,
    };
    go.g = read_u64(read, thread.tsd_base.wrapping_add_signed(offset))?;
    if go.g == 0 {
        return Some(());
    }

    let current = read_g(layout, go.g, read)?;
    let known = |g: u64| {
        if g == go.g {
            Some(current)
        } else {
            read_g(layout, g, read)
        }
    };
    let m = Some(current.m).filter(|&m| m != 0)?;
    let [g0, curg, vdso_sp] = read_fields(read, m, [layout.m_g0, layout.m_curg, layout.m_vdso_sp])?;
    let system = known(g0)?;
    go.g0 = g0;
    (go.g0_lo, go.g0_hi) = system.stack;
    go.g0_sp = system.sched_sp;
    go.vdso_sp = vdso_sp;

    // No goroutine is this thread's while the scheduler picks one, or hands one over.
    if curg == 0 {
        return Some(());
    }
    let goroutine = known(curg)?;
    if goroutine.m != m {
        return Some(());
    }
    (go.lo, go.hi) = goroutine.stack;
    go.sched_sp = goroutine.sched_sp;
    go.sched_pc = goroutine.sched_pc;
    go.sched_bp = goroutine.sched_bp;
    go.sched_lr = goroutine.sched_lr;
    go.curg = curg;
    Some(())
}

fn copy_goroutine(
    go: &mut RawGoStackRecord,
    limit: usize,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
    out: &mut Vec<u8>,
) {
    const PAGE: u64 = 4096;

    let stack = go.lo..go.hi;
    let from = if stack.contains(&go.vdso_sp) {
        go.vdso_sp.saturating_sub(GO_VDSO_FRAME).max(go.lo)
    } else {
        go.sched_sp
    };
    if !stack.contains(&from) {
        return;
    }

    go.copied_from = from;
    let end = go.hi.min(from.saturating_add(limit as u64));
    let start = out.len();
    let whole = usize::try_from(end - from).unwrap_or(0);
    out.resize(start + whole, 0);
    if out.get_mut(start..).is_some_and(|stack| read(from, stack)) {
        go.copied = u32::try_from(whole).unwrap_or(0);
        return;
    }

    out.truncate(start);
    let mut at = from;
    while at < end {
        let next = (at - at % PAGE + PAGE).min(end);
        let (start, size) = (out.len(), usize::try_from(next - at).unwrap_or(0));
        out.resize(start + size, 0);
        if !out.get_mut(start..).is_some_and(|page| read(at, page)) {
            out.truncate(start);
            break;
        }
        at = next;
    }
    go.copied = u32::try_from(at - from).unwrap_or(0);
}

// ---------------------------------------------------------------------------
// Shared runtime dispatch, layout binding, V8 frame decoding, and interleaving
// ---------------------------------------------------------------------------

/// Result of looking up a single thread's interpreted stacks in [`InterpretedStacks`].
pub enum ThreadStackLookup<'a> {
    None,
    Single(&'a InterpretedThread, &'a [InterpretedFrame]),
    Multiple(Vec<&'a InterpretedThread>),
}

/// Finds all interpreted thread entries matching `thread`.
#[must_use]
pub fn lookup_thread_stack(stacks: &InterpretedStacks, thread: ThreadId) -> ThreadStackLookup<'_> {
    let threads: Vec<_> = stacks
        .threads
        .iter()
        .filter(|interpreted| interpreted.thread == thread)
        .collect();
    match threads.as_slice() {
        [] => ThreadStackLookup::None,
        [single] => ThreadStackLookup::Single(single, stacks.frames_of(single)),
        _ => ThreadStackLookup::Multiple(threads),
    }
}

/// Splits an innermost-first interpreted frame slice into per-activation segments.
#[must_use]
pub fn split_interpreted_segments(frames: &[InterpretedFrame]) -> Vec<&[InterpretedFrame]> {
    frames.split_inclusive(|frame| frame.outermost).collect()
}

/// Plan for aligning interpreted segments against native interpreter activations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentSplicePlan<'a, T> {
    /// Extra innermost segments placed before frame 0 when the native stack is complete.
    pub leading: &'a [T],
    /// Segments paired in order with native activations (leftovers go past the native end).
    pub paired: &'a [T],
    /// `true` when `segments.len() == activation_count`.
    pub exact: bool,
}

/// Computes how interpreted segments align with native activations.
#[must_use]
pub fn plan_segment_splice<T>(
    segments: &[T],
    activation_count: usize,
    native_complete: bool,
) -> SegmentSplicePlan<'_, T> {
    let exact = segments.len() == activation_count;
    let (leading, paired) = if segments.len() > activation_count && native_complete {
        segments.split_at(segments.len() - activation_count)
    } else {
        (&[][..], segments)
    };
    SegmentSplicePlan {
        leading,
        paired,
        exact,
    }
}

/// Splices interpreted `segments` (innermost-first) into `native` frames
/// (innermost-first, flagged where an interpreter activation sits).
#[must_use]
pub fn splice_interpreted<T: Copy>(
    native: &[(T, bool)],
    segments: &[Vec<T>],
    native_complete: bool,
) -> (Vec<T>, bool) {
    let activations = native.iter().filter(|(_, activation)| *activation).count();
    let total = native.len() + segments.iter().map(Vec::len).sum::<usize>();
    let mut spliced = Vec::with_capacity(total);
    let plan = plan_segment_splice(segments, activations, native_complete);

    spliced.extend(plan.leading.iter().flatten().copied());
    let mut paired = plan.paired.iter();
    for &(frame, activation) in native {
        if activation {
            spliced.extend(paired.next().into_iter().flatten().copied());
        }
        spliced.push(frame);
    }
    spliced.extend(paired.flatten().copied());

    (spliced, plan.exact)
}

/// Places a thread's interpreted frames before their matching native activation indices.
#[must_use]
pub fn place_interpreted_calls(
    stacks: &InterpretedStacks,
    thread: ThreadId,
    activations: &[usize],
    natives: usize,
    native_complete: bool,
) -> (Vec<InterpretedCall>, Option<Truncation>) {
    let call = |frame: &InterpretedFrame, before: usize| {
        let wait = InterpretedWait::of_frame(frame);
        InterpretedCall {
            before: u32::try_from(before).unwrap_or(u32::MAX),
            function: wait.function,
            file: wait.file,
            line: wait.line,
            first_line: wait.first_line,
        }
    };

    let (interpreted, frames) = match lookup_thread_stack(stacks, thread) {
        ThreadStackLookup::None => {
            let truncation = (!activations.is_empty()).then_some(Truncation::InterpretedUnknown);
            return (Vec::new(), truncation);
        }
        ThreadStackLookup::Multiple(threads) => {
            let frames = threads
                .iter()
                .flat_map(|interpreted| stacks.frames_of(interpreted))
                .map(|frame| call(frame, natives))
                .collect();
            return (frames, Some(Truncation::InterpretedUnplaced));
        }
        ThreadStackLookup::Single(interpreted, frames) => (interpreted, frames),
    };

    let segments = split_interpreted_segments(frames);
    let plan = plan_segment_splice(&segments, activations.len(), native_complete);

    let mut placed = Vec::with_capacity(frames.len());
    for segment in plan.leading {
        placed.extend(segment.iter().map(|frame| call(frame, 0)));
    }
    let mut paired = plan.paired.iter();
    for &activation in activations {
        if let Some(segment) = paired.next() {
            placed.extend(segment.iter().map(|frame| call(frame, activation)));
        }
    }
    for segment in paired {
        placed.extend(segment.iter().map(|frame| call(frame, natives)));
    }

    let truncation = if plan.exact {
        interpreted
            .end
            .is_some()
            .then_some(Truncation::InterpretedEnded)
    } else {
        Some(Truncation::InterpretedUnplaced)
    };
    (placed, truncation)
}

/// Normalizes an [`InterpretedFrame`] into a [`RecordedFrame`] for presentation.
#[must_use]
pub fn recorded_frame_from_interpreted(frame: &InterpretedFrame) -> Option<RecordedFrame> {
    frame.function.clone().map(|function| RecordedFrame {
        function,
        language: frame.language,
        place: frame.place.clone(),
        first_line: frame.first_line,
        declared_in: None,
        generated: None,
        problem: None,
    })
}

/// Finds native frame indices that correspond to interpreter-loop activations of `model`.
#[must_use]
pub fn interpreter_activations(
    model: &dyn RuntimeModel,
    modules: &[UnwindModule<'_>],
    frames: &[SampledFrame],
) -> Vec<usize> {
    let names: Vec<Option<Arc<str>>> = frames
        .iter()
        .map(|frame| {
            let module = modules.get(frame.module?)?;
            (frame.role == CodeRole::Interpreter).then_some(())?;
            let address = module.loaded.load_bias.wrapping_unload(frame.address);
            Some(module.image.symbolize(address)?.name)
        })
        .collect();

    (0..frames.len())
        .filter(|&index| {
            let inner = index
                .checked_sub(1)
                .and_then(|inner| names.get(inner))
                .and_then(Option::as_deref);
            names
                .get(index)
                .and_then(Option::as_deref)
                .is_some_and(|name| {
                    model
                        .interpreted_runtime()
                        .is_some_and(|interp| interp.activation(name, inner))
                })
        })
        .collect()
}

/// Returns the call-site or exact instruction address for a raw sampled V8 frame.
#[must_use]
pub const fn native_v8_address(sampled: &RawV8Frame) -> VirtualAddress {
    if sampled.at_instruction == 0 {
        VirtualAddress::new(sampled.pc.wrapping_sub(1))
    } else {
        VirtualAddress::new(sampled.pc)
    }
}

/// Builds a [`SampledCodeFrame`] from a raw BPF/userspace V8 frame record.
#[must_use]
pub const fn sampled_code_frame(
    sampled: &RawV8Frame,
    generated: bool,
    after_call: bool,
) -> SampledCodeFrame {
    SampledCodeFrame {
        frame_pointer: sampled.fp,
        instruction: VirtualAddress::new(sampled.pc),
        after_call,
        generated,
        function: sampled.function,
        shared: sampled.shared,
        script: sampled.script,
        script_id: sampled.script_id,
        literal_id: sampled.literal_id,
        bytecode: sampled.bytecode,
        bytecode_offset: sampled.bytecode_offset,
    }
}

/// Decodes a raw `sampler_wire` V8 stack record when present and validly tagged.
#[must_use]
pub fn decode_v8_record(record: Option<&[u8]>) -> Option<sampler::V8Stack<'_>> {
    record
        .filter(|bytes| sampler::is_v8(bytes))
        .and_then(|bytes| sampler::decode_v8(bytes).ok())
}

/// Classifies a V8-owned native frame as active JS/builtin vs. C++-to-JS entry trampoline.
#[must_use]
pub fn classify_native_v8(is_generated: bool, symbol_name: Option<&str>) -> NativeV8 {
    if is_generated {
        return NativeV8::Active;
    }
    if symbol_name.is_some_and(is_v8_entry_builtin) {
        NativeV8::Entry
    } else {
        NativeV8::Active
    }
}

/// Computes the truncation reason for a decoded [`V8End`] status against native frames.
#[must_use]
pub fn v8_end_truncation(
    end: V8End,
    native_complete: bool,
    natives: &[(VirtualAddress, Option<u64>, NativeV8)],
    walked: &[(u64, VirtualAddress)],
) -> Option<Truncation> {
    let runs_v8 = natives.iter().any(|(_, _, kind)| *kind != NativeV8::None);
    match end {
        V8End::Complete => None,
        V8End::Bounded => Some(Truncation::InterpretedEnded),
        V8End::Unreadable => v8_unreadable_truncated(native_complete, natives, walked)
            .then_some(Truncation::InterpretedEnded),
        V8End::NoLayout => runs_v8.then_some(Truncation::InterpretedUnknown),
    }
}

/// Computes the truncation reason for a settled [`Sampled`] V8 stack against native frames.
#[must_use]
pub fn v8_truncation(
    sampled: &Sampled,
    native_complete: bool,
    natives: &[(VirtualAddress, Option<u64>, NativeV8)],
) -> Option<Truncation> {
    let runs_v8 = natives.iter().any(|(_, _, kind)| *kind != NativeV8::None);
    match sampled {
        Sampled::Unknown => runs_v8.then_some(Truncation::InterpretedUnknown),
        Sampled::Placed {
            frames,
            ended,
            unreadable,
        } => {
            let end = if *ended {
                V8End::Bounded
            } else if *unreadable {
                V8End::Unreadable
            } else {
                V8End::Complete
            };
            let walked: Vec<_> = frames
                .iter()
                .map(|frame| (frame.frame_pointer, frame.address))
                .collect();
            v8_end_truncation(end, native_complete, natives, &walked)
        }
        Sampled::None | Sampled::Frames { .. } => None,
    }
}

/// Converts a parsed V8 layout result into a wire [`RawV8Layout`].
pub fn v8_layout_from_result(
    v8_layout: &Result<microscope_lang_node::V8Layout, Arc<str>>,
) -> Result<RawV8Layout, String> {
    match v8_layout {
        Ok(layout) => {
            sampler::v8_layout(layout).map_err(|missing| format!("V8's layout has no {missing}"))
        }
        Err(why) => Err(why.to_string()),
    }
}

/// Binds a V8 layout and its current-isolate TLS location at `bias`.
pub fn bind_v8_layout(
    v8_layout: &Result<microscope_lang_node::V8Layout, Arc<str>>,
    isolate: Option<&Result<crate::ThreadLocal, Arc<str>>>,
    bias: Option<LoadBias>,
) -> (Result<RawV8Layout, String>, Option<Arc<str>>) {
    let mut layout = v8_layout_from_result(v8_layout);
    let placed: Result<(), Arc<str>> = match isolate {
        Some(Ok(crate::ThreadLocal::Slot(_) | crate::ThreadLocal::MachOTlv(_)))
            if bias.is_none() =>
        {
            Err("its slot of the current isolate is not yet mapped".into())
        }
        Some(Ok(place)) => layout.as_mut().map_or(Ok(()), |layout| {
            layout
                .place_isolate(*place, bias.unwrap_or_default())
                .map_err(Arc::from)
        }),
        Some(Err(why)) => {
            Err(format!("its variable of the current isolate is not found: {why}").into())
        }
        None => Err("its image names no variable of the current isolate".into()),
    };
    let unplaced = placed
        .err()
        .map(|why| format!("samples have no isolate labels: {why}").into());
    (layout, unplaced)
}

/// Detects the JIT-code [`RuntimeModel`] (V8/Node) for `image`, if any.
#[must_use]
pub fn detect_v8_model(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
) -> Option<Arc<dyn RuntimeModel>> {
    crate::runtime_extensions::detect_runtimes(image)
        .into_iter()
        .flatten()
        .find(|model| {
            model
                .jit_code()
                .is_some_and(JitCodeRuntime::owns_generated_code)
        })
}

/// Detects the interpreted [`RuntimeModel`] (CPython) that can walk threads in `stop`.
#[must_use]
pub fn detect_python_model(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
    stop: &LiveStop<'_>,
) -> Option<Arc<dyn RuntimeModel>> {
    crate::runtime_extensions::detect_runtimes(image)
        .into_iter()
        .flatten()
        .find(|model| {
            model
                .interpreted_runtime()
                .and_then(|interp| interp.walked_threads(stop))
                .is_some()
        })
}

/// Detects the Go stack layout for `image` bound at optional `bias`.
#[must_use]
pub fn detect_go_layout(
    image: &dyn RuntimeImage,
    bias: Option<LoadBias>,
) -> Option<Result<RawGoLayout, String>> {
    let layout = runtime_model::go_stack_layout(image)?.ok()?;
    Some(sampler::go_layout(&layout, bias).map_err(str::to_owned))
}

#[cfg(test)]
#[path = "interpreted_walk_tests.rs"]
mod tests;
