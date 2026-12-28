use std::collections::BTreeMap;

use super::super::sampler_wire::{V8End, V8Isolate, decode_go, decode_v8, go_stacks};
use super::*;
use crate::VirtualAddress;
use crate::unwind::sample::OtherStacks as _;

const LAYOUT: RawGoLayout = RawGoLayout {
    g_m: 16,
    g_stack_lo: 0,
    g_stack_hi: 8,
    sched_sp: 24,
    sched_pc: 32,
    sched_bp: 40,
    sched_lr: 48,
    m_g0: 0,
    m_curg: 16,
    m_vdso_sp: 24,
    tls_place: GO_TLS_SLOT,
    pad: 0,
    tls_offset: 0,
    tls_slot: 0x100,
};
const G0: u64 = 0x3000;
const CURG: u64 = 0x4000;
const M: u64 = 0x5000;
const TSD: u64 = 0x9000;
const TASK: std::ops::Range<u64> = 0x1_0000..0x1_3000;
const ON_SYSTEM: u64 = 0x2_0100;

/// A thread on its system stack whose goroutine left its own at `0x1_1ff0`.
fn memory() -> BTreeMap<u64, u64> {
    let mut words: BTreeMap<u64, u64> = TASK.step_by(8).map(|at| (at, at + 1)).collect();
    words.extend([
        (LAYOUT.tls_slot, 0x18),
        (TSD + 0x18, G0),
        (G0, 0x2_0000),
        (G0 + 8, 0x2_8000),
        (G0 + 16, M),
        (G0 + 24, 0x2_7f00),
        (G0 + 32, 0),
        (G0 + 40, 0),
        (G0 + 48, 0),
        (M, G0),
        (M + 8, 0),
        (M + 16, CURG),
        (M + 24, 0),
        (CURG, TASK.start),
        (CURG + 8, TASK.end),
        (CURG + 16, M),
        (CURG + 24, 0x1_1ff0),
        (CURG + 32, 0x40_1000),
        (CURG + 40, 0x1_2000),
        (CURG + 48, 0x40_2000),
    ]);
    words
}

fn recorded(memory: &BTreeMap<u64, u64>, sp: u64, limit: usize) -> Vec<u8> {
    let read = |address: u64, out: &mut [u8]| {
        out.chunks_mut(8).enumerate().all(|(index, word)| {
            let found = memory.get(&(address + 8 * index as u64));
            found.is_some_and(|value| {
                word.copy_from_slice(&value.to_le_bytes()[..word.len()]);
                true
            })
        })
    };
    let thread = GoThreadAt {
        capture_tid: 8,
        pid: 7,
        sp,
        tsd_base: TSD,
    };
    let mut out = vec![1, 2, 3];
    read_go_stacks(&LAYOUT, thread, limit, &read, &mut out);
    out
}

/// The first and last words copied of the goroutine's stack.
fn copied(record: &[u8]) -> Option<(u64, u64)> {
    let go = go_stacks(Some(record)).expect("a record");
    let mut read = TASK
        .step_by(8)
        .filter(|&at| go.read_u64(VirtualAddress::new(at)) == Some(at + 1));
    let first = read.next()?;
    Some((first, read.last().unwrap_or(first)))
}

#[test]
fn a_go_thread_off_its_goroutine_records_that_stack_from_where_it_left() {
    let memory = memory();
    let last = TASK.end - 8;
    assert_eq!(
        copied(&recorded(&memory, ON_SYSTEM, 1 << 16)),
        Some((0x1_1ff0, last))
    );
    assert_eq!(
        copied(&recorded(&memory, ON_SYSTEM, 32)),
        Some((0x1_1ff0, 0x1_2008))
    );
    assert_eq!(copied(&recorded(&memory, TASK.start + 64, 1 << 16)), None);

    // Calling the vDSO, it is as deep as its frame there and not as it last left.
    let mut calling = memory.clone();
    calling.insert(M + 24, 0x1_2800);
    assert_eq!(
        copied(&recorded(&calling, ON_SYSTEM, 1 << 16)),
        Some((0x1_2800 - 128, last))
    );

    // A page that cannot be read costs only what is past it.
    let mut torn = memory;
    torn.remove(&0x1_2100);
    assert_eq!(
        copied(&recorded(&torn, ON_SYSTEM, 1 << 16)),
        Some((0x1_1ff0, 0x1_1ff8))
    );
}

/// The program is stopped while this reads it, so each struct costs one read.
#[test]
fn a_go_thread_is_read_a_struct_at_a_time() {
    let memory = memory();
    let reads_with = |layout: RawGoLayout, g: u64, sp: u64| {
        let reads = std::cell::Cell::new(0);
        let read = |address: u64, out: &mut [u8]| {
            reads.set(reads.get() + 1);
            for (index, word) in out.chunks_mut(8).enumerate() {
                let at = address + 8 * index as u64;
                let value = if at == TSD + 0x18 {
                    g
                } else {
                    memory.get(&at).copied().unwrap_or(0)
                };
                word.copy_from_slice(&value.to_le_bytes()[..word.len()]);
            }
            true
        };
        let thread = GoThreadAt {
            capture_tid: 8,
            pid: 7,
            sp,
            tsd_base: TSD,
        };
        let mut out = Vec::new();
        read_go_stacks(&layout, thread, 1 << 16, &read, &mut out);
        (reads.get(), out)
    };

    let (reads, near) = reads_with(LAYOUT, CURG, TASK.start + 64);
    assert_eq!(reads, 5);

    // On its system stack it has a goroutine's to read too, and that stack.
    assert_eq!(reads_with(LAYOUT, G0, ON_SYSTEM).0, 6);

    // Fields too far apart for one read are read alone, and say the same.
    let far = RawGoLayout {
        m_vdso_sp: 4096,
        ..LAYOUT
    };
    let (reads, apart) = reads_with(far, CURG, TASK.start + 64);
    assert_eq!((reads, apart), (7, near));
}

#[test]
fn a_go_thread_without_a_goroutine_says_so_and_an_unreadable_one_says_nothing() {
    let mut scheduling = memory();
    scheduling.insert(M + 16, 0);
    assert_eq!(copied(&recorded(&scheduling, ON_SYSTEM, 1 << 16)), None);

    let mut handed_over = memory();
    handed_over.insert(CURG + 16, 0x7777);
    assert_eq!(copied(&recorded(&handed_over, ON_SYSTEM, 1 << 16)), None);

    let mut unreadable = memory();
    unreadable.remove(&(CURG + 32));
    let record = recorded(&unreadable, ON_SYSTEM, 1 << 16);
    assert!(decode_go(&record).is_ok() && go_stacks(Some(&record)).is_none());
}

/// At offset zero is the thread's control block, which starts with its own address.
#[test]
fn a_v8_thread_has_no_isolate_until_the_linker_fills_its_slot() {
    const SLOT: u64 = 0x100;
    const VARIABLE: i64 = -0x40;
    const ISOLATE: u64 = 0x7000_1000;

    let isolate = |slot: i64| {
        let layout = RawV8Layout {
            isolate_place: V8_ISOLATE_SLOT,
            isolate_slot: SLOT,
            ..RawV8Layout::new_zeroed()
        };
        let words = BTreeMap::from([
            (SLOT, slot.cast_unsigned()),
            (TSD, TSD),
            (TSD.wrapping_add_signed(VARIABLE), ISOLATE),
        ]);
        let read = |address: u64, out: &mut [u8]| {
            words.get(&address).is_some_and(|value| {
                out.copy_from_slice(&value.to_le_bytes()[..out.len()]);
                true
            })
        };
        let thread = V8WalkThread {
            capture_tid: 8,
            pid: 7,
            fp: 0,
            pc: 0,
            tsd_base: TSD,
        };
        let mut out = Vec::new();
        walk_v8(&layout, thread, &read, &mut out);
        decode_v8(&out).expect("a record").isolate
    };

    assert_eq!(isolate(0), V8Isolate::Unreadable);
    assert_eq!(isolate(VARIABLE), V8Isolate::Read(ISOLATE));
}

#[test]
fn walk_v8_captures_deep_js_recursion_past_64_frames_and_bounds_at_cap() {
    const TAG: u32 = 1;
    const FN_MAP: u64 = 0x2000 + TAG as u64;
    const SHARED_MAP: u64 = 0x2100 + TAG as u64;
    const SHARED_OBJ: u64 = 0x3000 + TAG as u64;
    const FN_OBJ: u64 = 0x4000 + TAG as u64;
    const MARKER: u64 = 0x5000 + TAG as u64;
    const FN_TYPE: u32 = 100;
    const SHARED_TYPE: u32 = 101;
    const SCRIPT_TYPE: u32 = 102;

    let layout = RawV8Layout {
        fp_function: -8,
        fp_marker: -16,
        fp_bytecode_array: -24,
        fp_bytecode_offset: -32,
        heap_object_tag_mask: 3,
        heap_object_tag: TAG,
        object_map: 0,
        map_instance_type: 8,
        first_function_type: FN_TYPE,
        last_function_type: FN_TYPE,
        shared_type: SHARED_TYPE,
        script_type: SCRIPT_TYPE,
        function_shared: 16,
        shared_script: 24,
        shared_literal_id: 32,
        script_id: 16,
        ..RawV8Layout::new_zeroed()
    };

    let build_chain = |depth: usize| {
        let mut mem: BTreeMap<u64, u64> = BTreeMap::from([
            (FN_MAP - u64::from(TAG) + 8, u64::from(FN_TYPE)),
            (SHARED_MAP - u64::from(TAG) + 8, u64::from(SHARED_TYPE)),
            (FN_OBJ - u64::from(TAG), FN_MAP),
            (FN_OBJ - u64::from(TAG) + 16, SHARED_OBJ),
            (SHARED_OBJ - u64::from(TAG), SHARED_MAP),
            (SHARED_OBJ - u64::from(TAG) + 24, 0),
            (SHARED_OBJ - u64::from(TAG) + 32, 7),
        ]);
        let base_fp = 0x10_0000_u64;
        for i in 0..depth {
            let fp = base_fp + (i as u64) * 0x40;
            let caller_fp = if i + 1 < depth { fp + 0x40 } else { 0 };
            let caller_pc = 0x80_0000 + ((i + 1) as u64) * 0x10;
            mem.insert(fp, caller_fp);
            mem.insert(fp + 8, caller_pc);
            mem.insert(fp - 8, FN_OBJ);
            mem.insert(fp - 16, MARKER);
            mem.insert(fp - 24, 0);
            mem.insert(fp - 32, 0);
        }
        let read = move |address: u64, out: &mut [u8]| {
            let aligned = address & !7;
            let Ok(shift) = usize::try_from(address - aligned) else {
                return false;
            };
            let Some(&word) = mem.get(&aligned) else {
                return false;
            };
            let bytes = word.to_le_bytes();
            let Some(slice) = bytes.get(shift..shift + out.len()) else {
                return false;
            };
            out.copy_from_slice(slice);
            true
        };
        let mut out = Vec::new();
        walk_v8(
            &layout,
            V8WalkThread {
                capture_tid: 8,
                pid: 7,
                fp: base_fp,
                pc: 0x80_0000,
                tsd_base: 0,
            },
            &read,
            &mut out,
        );
        out
    };

    // 120-deep recursion completes cleanly without truncating at the old 64-frame cap.
    let deep = build_chain(120);
    let parsed = decode_v8(&deep).expect("decode deep v8 stack");
    assert_eq!(parsed.end, V8End::Complete);
    assert_eq!(parsed.frames.len(), 120);

    // A 300-deep chain bounds cleanly at V8_FRAMES (256) with V8End::Bounded.
    let capped = build_chain(300);
    let parsed_cap = decode_v8(&capped).expect("decode capped v8 stack");
    assert_eq!(parsed_cap.end, V8End::Bounded);
    assert_eq!(parsed_cap.frames.len(), 256);
}

#[test]
fn walk_python_walks_deep_chains_up_to_256_frames_and_marks_bounded_beyond() {
    use super::super::sampler_wire::{StackEnd as PyEnd, decode as decode_py};

    let layout = RawPyLayout {
        thread_native_id: 0,
        thread_current_frame: 8,
        cframe_current_frame: ABSENT,
        thread_base_frame: ABSENT,
        thread_running_task: ABSENT,
        thread_holds_gil: ABSENT,
        thread_gil_requested: ABSENT,
        thread_interp: ABSENT,
        interp_ceval_gil: ABSENT,
        gil_locked: ABSENT,
        gil_holder: ABSENT,
        gil_enabled: ABSENT,
        frame_executable: 0,
        frame_previous: 8,
        frame_instruction: 16,
        frame_owner: 24,
        frame_tlbc_index: ABSENT,
        code_qualname: 0,
        code_firstlineno: 8,
        code_linetable: 16,
        code_code_adaptive: 24,
        code_tlbc: ABSENT,
        code_array_size: ABSENT,
        code_array_entries: ABSENT,
        stack_refs: 0,
        owner_entry: 3,
        runtime_interpreters_head: ABSENT,
        interp_next: ABSENT,
        interp_threads_head: ABSENT,
        thread_next: ABSENT,
        frame_function: ABSENT,
        pad: 0,
        runtime: 0,
        ns_dev: 0,
        ns_ino: 0,
    };

    let walk_depth = |depth: usize| -> Vec<u8> {
        let mut mem: BTreeMap<u64, u64> = BTreeMap::new();
        let state = 0x10_0000_u64;
        let code = 0x20_0000_u64;
        let base_frame = 0x30_0000_u64;

        mem.insert(state, 42); // native_id
        mem.insert(state + 8, base_frame); // current_frame
        mem.insert(code, 0x9001); // qualname
        mem.insert(code + 8, 10); // firstlineno
        mem.insert(code + 16, 0x9002); // linetable

        for i in 0..depth {
            let f = base_frame + (i as u64) * 32;
            let prev = if i + 1 < depth { f + 32 } else { 0 };
            mem.insert(f, code);
            mem.insert(f + 8, prev);
            mem.insert(f + 16, code + 24);
            mem.insert(f + 24, 0); // owner = thread frame (not entry)
        }

        let read = |addr: u64, out: &mut [u8]| {
            let aligned = addr & !7;
            let shift = (addr & 7) as usize;
            let Some(&word) = mem.get(&aligned) else {
                return false;
            };
            let bytes = word.to_le_bytes();
            let Some(slice) = bytes.get(shift..shift + out.len()) else {
                return false;
            };
            out.copy_from_slice(slice);
            true
        };
        let mut out = Vec::new();
        walk_python(&layout, 8, 7, 42, state, &read, &mut out);
        out
    };

    // 200-deep recursion completes cleanly without truncating at the old 128-frame cap.
    let deep = walk_depth(200);
    let parsed = decode_py(&deep).expect("decode deep py stack");
    assert_eq!(parsed.end, PyEnd::Complete);
    assert_eq!(parsed.frames.len(), 200);

    // 300-deep recursion caps cleanly at PY_FRAMES (256) with PyEnd::Bounded.
    let capped = walk_depth(300);
    let parsed_cap = decode_py(&capped).expect("decode capped py stack");
    assert_eq!(parsed_cap.end, PyEnd::Bounded);
    assert_eq!(parsed_cap.frames.len(), 256);
}

#[test]
fn walk_python_untags_stack_refs_and_reports_gil_and_base_frame_states() {
    use super::super::sampler_wire::{Gil, StackEnd as PyEnd, decode as decode_py};

    let layout = RawPyLayout {
        thread_native_id: 0,
        thread_current_frame: 8,
        cframe_current_frame: ABSENT,
        thread_base_frame: 16,
        thread_running_task: ABSENT,
        thread_holds_gil: 24,
        thread_gil_requested: 28,
        thread_interp: ABSENT,
        interp_ceval_gil: ABSENT,
        gil_locked: ABSENT,
        gil_holder: ABSENT,
        gil_enabled: ABSENT,
        frame_executable: 0,
        frame_previous: 8,
        frame_instruction: 16,
        frame_owner: 24,
        frame_tlbc_index: ABSENT,
        code_qualname: 0,
        code_firstlineno: 8,
        code_linetable: 16,
        code_code_adaptive: 24,
        code_tlbc: ABSENT,
        code_array_size: ABSENT,
        code_array_entries: ABSENT,
        stack_refs: 1,
        owner_entry: 3,
        runtime_interpreters_head: ABSENT,
        interp_next: ABSENT,
        interp_threads_head: ABSENT,
        thread_next: ABSENT,
        frame_function: ABSENT,
        pad: 0,
        runtime: 0,
        ns_dev: 0,
        ns_ino: 0,
    };

    let state = 0x10_0000_u64;
    let code = 0x20_0000_u64;
    let frame = 0x30_0000_u64;
    let base = 0x30_0100_u64;

    let run = |executable: u64, prev: u64, holds_gil: u32, gil_req: u32| -> Vec<u8> {
        let mut mem: BTreeMap<u64, u64> = BTreeMap::from([
            (state, 42),
            (state + 8, frame),
            (state + 16, base),
            (
                state + 24,
                u64::from(holds_gil) | (u64::from(gil_req) << 32),
            ),
            (code, 0x9001),
            (code + 8, 12),
            (code + 16, 0x9002),
            (frame, executable),
            (frame + 8, prev),
            (frame + 16, code + 26),
            (frame + 24, 0),
        ]);
        let _ = &mut mem;
        let read = |addr: u64, out: &mut [u8]| {
            let aligned = addr & !7;
            let shift = (addr & 7) as usize;
            let Some(&word) = mem.get(&aligned) else {
                return false;
            };
            let bytes = word.to_le_bytes();
            let Some(slice) = bytes.get(shift..shift + out.len()) else {
                return false;
            };
            out.copy_from_slice(slice);
            true
        };
        let mut out = Vec::new();
        walk_python(&layout, 8, 7, 42, state, &read, &mut out);
        out
    };

    // Deferred `_PyStackRef` tag bit 0 (`code | 1`) untags cleanly to `code`.
    let held = run(code | 1, base, 1, 0);
    let parsed = decode_py(&held).expect("decode tagged stack ref");
    assert_eq!((parsed.end, parsed.gil), (PyEnd::Complete, Gil::Held));
    assert_eq!(parsed.frames.len(), 1);
    assert_eq!(parsed.frames[0].code, code);
    assert_eq!(parsed.frames[0].offset, 2);

    // Reaching null before `base_frame` marks `BeforeBase`, and `gil_req != 0` reports `Waiting`.
    let before_base = run(code, 0, 0, 1);
    let parsed = decode_py(&before_base).expect("decode before base");
    assert_eq!((parsed.end, parsed.gil), (PyEnd::BeforeBase, Gil::Waiting));

    // A non-pointer `_PyStackRef` tag (bits `0b10` or `0b11`) aborts as unreadable.
    let bad_tag = run(code | 3, base, 0, 0);
    let parsed = decode_py(&bad_tag).expect("decode bad tag");
    assert_eq!((parsed.end, parsed.gil), (PyEnd::Unreadable, Gil::Released));
    assert!(parsed.frames.is_empty());
}
