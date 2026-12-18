//! OS-neutral zero-unsafe userspace stack walker for interpreted runtimes
//! (CPython, and extensible to V8/Go) producing exact `sampler_wire` binary
//! records consumed by `profiler/record::Processor` and `profiler/interpreted.rs`.
//!
//! Used by non-eBPF sampling backends (macOS Mach suspend-and-copy, and future
//! Windows/BSD backends) so 100% of frame naming, GIL attribution, and stack
//! splicing is shared across all operating systems.

#![allow(dead_code)]

use zerocopy::IntoBytes as _;

use super::sampler_wire::{
    ABSENT, NO_OFFSET, RECORD_PY_STACK, RawPyFrame, RawPyLayout, RawPyStackRecord, RawRecord,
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
