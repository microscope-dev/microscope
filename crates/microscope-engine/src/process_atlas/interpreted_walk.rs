//! OS-neutral zero-unsafe userspace stack walker for interpreted runtimes
//! (CPython, V8, and Go) producing exact `sampler_wire` binary
//! records consumed by `profiler/record::Processor` and `profiler/interpreted.rs`.
//!
//! Used by non-eBPF sampling backends (macOS Mach suspend-and-copy, and future
//! Windows/BSD backends) so 100% of frame naming, GIL attribution, and stack
//! splicing is shared across all operating systems.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use zerocopy::{FromZeros as _, IntoBytes as _};

use super::sampler_wire::{
    ABSENT, GO_TLS_OFFSET, GO_TLS_SLOT, NO_OFFSET, RECORD_GO_STACK, RECORD_PY_STACK,
    RECORD_V8_STACK, RawGoLayout, RawGoStackRecord, RawPyFrame, RawPyLayout, RawPyStackRecord,
    RawRecord, RawV8Frame, RawV8Layout, RawV8StackRecord, V8_ISOLATE_MACHO_TLV, V8_ISOLATE_OFFSET,
    V8_ISOLATE_SLOT,
};

const PY_FRAMES: usize = 128;
const PY_SEARCH: usize = 1024;

const PY_END_COMPLETE: u8 = 0;
const PY_END_BOUNDED: u8 = 1;
const PY_END_UNREADABLE: u8 = 2;
const PY_END_NO_THREAD: u8 = 4;
const PY_END_BEFORE_BASE: u8 = 6;

const PY_GIL_UNKNOWN: u8 = 0;
const PY_GIL_HELD: u8 = 1;
const PY_GIL_WAITING: u8 = 2;
const PY_GIL_RELEASED: u8 = 3;
const PY_GIL_OFF: u8 = 4;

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
    // CPython 3.14+ stores tagged `_PyStackRef` values in `f_executable`: tag
    // bits 0..=1 encode deferred/owned heap pointers, higher tags are non-code.
    if (executable & 3) > 1 {
        return 0;
    }
    executable & !1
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

/// Walks the CPython `_PyInterpreterFrame` chain for one thread and appends an
/// encoded `RawPyStackRecord` + `[RawPyFrame]` payload into `out`.
///
/// Returns the resolved `PyThreadState*` address (for per-thread caching).
#[expect(
    clippy::too_many_lines,
    reason = "single pass mirroring BPF py_walk state and frame traversal"
)]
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

                let (Some(executable), Some(instruction), Some(previous), Some(owner)) = (
                    read_u64(read, frame.wrapping_add(u64::from(layout.frame_executable))),
                    read_u64(
                        read,
                        frame.wrapping_add(u64::from(layout.frame_instruction)),
                    ),
                    read_u64(read, frame.wrapping_add(u64::from(layout.frame_previous))),
                    read_u8(read, frame.wrapping_add(u64::from(layout.frame_owner))),
                ) else {
                    header.end = PY_END_UNREADABLE;
                    break;
                };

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
                        header.end = PY_END_UNREADABLE;
                        break;
                    }
                    let (Some(qualname), Some(linetable), Some(first_line)) = (
                        read_u64(read, code.wrapping_add(u64::from(layout.code_qualname))),
                        read_u64(read, code.wrapping_add(u64::from(layout.code_linetable))),
                        read_i32(read, code.wrapping_add(u64::from(layout.code_firstlineno))),
                    ) else {
                        header.end = PY_END_UNREADABLE;
                        break;
                    };
                    raw.code = code;
                    raw.qualname = qualname;
                    raw.linetable = linetable;
                    raw.first_line = first_line;
                    if layout.frame_function != ABSENT
                        && let Some(func) =
                            read_u64(read, frame.wrapping_add(u64::from(layout.frame_function)))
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

    out.reserve(total_size);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(frames.as_bytes());
    state
}

const V8_FRAMES: usize = 256;
const V8_STEPS: usize = 512;

const V8_END_COMPLETE: u8 = 0;
const V8_END_BOUNDED: u8 = 1;
const V8_END_UNREADABLE: u8 = 2;

const V8_ISOLATE_NOT_READ: u8 = 0;
const V8_ISOLATE_READ: u8 = 1;
const V8_ISOLATE_UNREADABLE: u8 = 2;

fn read_u16(read: &dyn Fn(u64, &mut [u8]) -> bool, addr: u64) -> Option<u16> {
    let mut buf = [0_u8; 2];
    read(addr, &mut buf).then(|| u16::from_le_bytes(buf))
}

const fn v8_is_heap_object(layout: &RawV8Layout, word: u64) -> bool {
    (word & layout.heap_object_tag_mask as u64) == layout.heap_object_tag as u64
        && word > layout.heap_object_tag as u64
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

/// Walks the V8 frame-pointer chain for one thread and appends an encoded
/// `RawV8StackRecord` + `[RawV8Frame]` payload into `out`.
#[expect(
    clippy::too_many_lines,
    reason = "single pass mirroring BPF v8_walk frame validation and pointer chasing"
)]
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

    let tag = u64::from(layout.heap_object_tag);
    let mut frames = Vec::with_capacity(16);

    for step in 0..V8_STEPS {
        if fp == 0 {
            header.end = V8_END_COMPLETE;
            break;
        }
        if frames.len() >= V8_FRAMES {
            break;
        }

        if let Some(marker) = read_u64(read, fp.wrapping_add_signed(i64::from(layout.fp_marker)))
            && v8_is_heap_object(layout, marker)
            && let Some(function) =
                read_u64(read, fp.wrapping_add_signed(i64::from(layout.fp_function)))
            && v8_is_heap_object(layout, function)
            && let Some(ftype) = v8_instance_type(layout, function, read)
            && (layout.first_function_type..=layout.last_function_type).contains(&ftype)
            && let Some(shared) = read_u64(
                read,
                function
                    .wrapping_sub(tag)
                    .wrapping_add(u64::from(layout.function_shared)),
            )
            && v8_is_heap_object(layout, shared)
            && v8_instance_type(layout, shared, read) == Some(layout.shared_type)
        {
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

            frames.push(RawV8Frame {
                fp,
                pc,
                function,
                shared,
                script,
                script_id,
                bytecode,
                bytecode_offset,
                literal_id,
                at_instruction: u32::from(step == 0),
            });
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

    out.reserve(total_size);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(frames.as_bytes());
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
    /// A function that calls the vDSO has its own frame this far below the stack
    /// pointer it keeps, which is its caller's.
    const VDSO_FRAME: u64 = 128;
    const PAGE: u64 = 4096;

    let stack = go.lo..go.hi;
    let from = if stack.contains(&go.vdso_sp) {
        go.vdso_sp.saturating_sub(VDSO_FRAME).max(go.lo)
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

#[cfg(test)]
#[path = "interpreted_walk_tests.rs"]
mod tests;
