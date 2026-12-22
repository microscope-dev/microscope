use std::collections::BTreeMap;

use super::super::sampler_wire::{V8Isolate, decode_go, decode_v8, go_stacks};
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
