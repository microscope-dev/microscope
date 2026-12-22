//! OS-neutral zero-unsafe encoder producing `perf_decode`-compatible binary
//! records for non-Linux sampling backends (macOS Mach suspend-and-copy,
//! future Windows ETW / BSD backends).

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use super::perf_decode::{AARCH64_DWARF_REGISTERS, ABI_AARCH64};

const RECORD_LOST: u32 = 2;
const RECORD_COMM: u32 = 3;
const RECORD_EXIT: u32 = 4;
const RECORD_FORK: u32 = 7;
const RECORD_SAMPLE: u32 = 9;
const RECORD_MMAP2: u32 = 10;
const RECORD_LOST_SAMPLES: u32 = 13;
const RECORD_SWITCH: u32 = 14;

const MISC_COMM_EXEC: u16 = 1 << 13;
const MISC_SWITCH_OUT: u16 = 1 << 13;
const MISC_SWITCH_OUT_PREEMPT: u16 = 1 << 14;
const MISC_USER: u16 = 2;

const PROT_EXEC: u32 = 4;
const PROT_READ: u32 = 1;

fn push_header(out: &mut Vec<u8>, kind: u32, misc: u16) -> usize {
    let start = out.len();
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&misc.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    start
}

fn finish_record(out: &mut Vec<u8>, start: usize) -> bool {
    let pad = (8 - ((out.len() - start) & 7)) & 7;
    out.resize(out.len() + pad, 0);
    let len = out.len() - start;
    if let Ok(size) = u16::try_from(len)
        && let Some(slot) = out.get_mut(start + 6..start + 8)
    {
        slot.copy_from_slice(&size.to_le_bytes());
        true
    } else {
        out.truncate(start);
        false
    }
}

fn push_sample_id(out: &mut Vec<u8>, pid: u32, tid: u32, time: u64, identifier: u64, cpu: u32) {
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.extend_from_slice(&identifier.to_le_bytes());
    out.extend_from_slice(&cpu.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
}

/// Encodes an `AArch64` user-mode `RECORD_SAMPLE` with 33 DWARF registers
/// (`x0..x28, fp, lr, sp, pc`) and an optional copied user stack slice.
#[expect(
    clippy::too_many_arguments,
    reason = "matches the fields of a single perf RECORD_SAMPLE frame"
)]
pub fn encode_sample_aarch64(
    out: &mut Vec<u8>,
    identifier: u64,
    pid: u32,
    tid: u32,
    time: u64,
    cpu: u32,
    period: u64,
    registers: &[u64; AARCH64_DWARF_REGISTERS.len()],
    stack: &[u8],
) {
    // Clamp stack so the total record size fits inside perf's u16 length field (max 65528 bytes).
    // Header(8) + id(8) + ip(8) + pid/tid(8) + time(8) + cpu/res(8) + period(8) + nr(8)
    // + abi(8) + regs(33*8=264) + stack_size(8) + dyn_size(8) = 352 bytes overhead.
    const MAX_STACK: usize = 65_120;
    let used = stack.len().min(MAX_STACK);
    let padded_stack = (used + 7) & !7;

    let start = push_header(out, RECORD_SAMPLE, MISC_USER);
    let [.., instruction] = registers;
    out.extend_from_slice(&identifier.to_le_bytes());
    out.extend_from_slice(&instruction.to_le_bytes());
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.extend_from_slice(&cpu.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&period.to_le_bytes());
    // Callchain length = 0 (unwinding uses DWARF/compact unwind + copied user stack).
    out.extend_from_slice(&0_u64.to_le_bytes());
    out.extend_from_slice(&ABI_AARCH64.to_le_bytes());
    for &reg in registers {
        out.extend_from_slice(&reg.to_le_bytes());
    }
    if padded_stack == 0 {
        out.extend_from_slice(&0_u64.to_le_bytes());
    } else {
        out.extend_from_slice(&(padded_stack as u64).to_le_bytes());
        if let Some(bytes) = stack.get(..used) {
            out.extend_from_slice(bytes);
        }
        out.resize(out.len() + (padded_stack - used), 0);
        out.extend_from_slice(&(used as u64).to_le_bytes());
    }
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_SAMPLE` carrying an opaque interpreted/runtime stack
/// payload (`Record::Output` in `perf_decode`) for `outputs`-registered IDs.
pub fn encode_output(
    out: &mut Vec<u8>,
    identifier: u64,
    pid: u32,
    tid: u32,
    time: u64,
    cpu: u32,
    data: &[u8],
) {
    let Ok(size) = u32::try_from(data.len()) else {
        return;
    };
    let start = push_header(out, RECORD_SAMPLE, MISC_USER);
    out.extend_from_slice(&identifier.to_le_bytes());
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.extend_from_slice(&cpu.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(data);
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_MMAP2` mapping event for a Mach-O executable or dylib.
#[expect(
    clippy::too_many_arguments,
    reason = "matches the fields of a perf RECORD_MMAP2 record"
)]
pub fn encode_mmap2(
    out: &mut Vec<u8>,
    identifier: u64,
    pid: u32,
    tid: u32,
    start_addr: u64,
    length: u64,
    file_offset: u64,
    inode: u64,
    executable: bool,
    path: &[u8],
    time: u64,
) {
    let start = push_header(out, RECORD_MMAP2, MISC_USER);
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(&start_addr.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&file_offset.to_le_bytes());
    // maj(4) + min(4) + ino(8) + ino_generation(8) = 24 bytes
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&inode.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());
    let prot = if executable {
        PROT_READ | PROT_EXEC
    } else {
        PROT_READ
    };
    out.extend_from_slice(&prot.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(path);
    out.push(0);
    let pad = (8 - ((out.len() - start) & 7)) & 7;
    out.resize(out.len() + pad, 0);
    push_sample_id(out, pid, tid, time, identifier, 0);
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_COMM` process/thread name event.
pub fn encode_comm(
    out: &mut Vec<u8>,
    identifier: u64,
    pid: u32,
    tid: u32,
    name: &[u8],
    exec: bool,
    time: u64,
) {
    let misc = if exec { MISC_COMM_EXEC } else { 0 };
    let start = push_header(out, RECORD_COMM, misc);
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(name);
    out.push(0);
    let pad = (8 - ((out.len() - start) & 7)) & 7;
    out.resize(out.len() + pad, 0);
    push_sample_id(out, pid, tid, time, identifier, 0);
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_FORK` process/thread creation event.
#[allow(clippy::similar_names)]
pub fn encode_fork(
    out: &mut Vec<u8>,
    identifier: u64,
    child_pid: u32,
    parent_pid: u32,
    child_tid: u32,
    parent_tid: u32,
    time: u64,
) {
    let start = push_header(out, RECORD_FORK, 0);
    out.extend_from_slice(&child_pid.to_le_bytes());
    out.extend_from_slice(&parent_pid.to_le_bytes());
    out.extend_from_slice(&child_tid.to_le_bytes());
    out.extend_from_slice(&parent_tid.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    push_sample_id(out, child_pid, child_tid, time, identifier, 0);
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_EXIT` thread/process exit event.
pub fn encode_exit(out: &mut Vec<u8>, identifier: u64, pid: u32, tid: u32, time: u64) {
    let start = push_header(out, RECORD_EXIT, 0);
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&pid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(&tid.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    push_sample_id(out, pid, tid, time, identifier, 0);
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_SWITCH` scheduling transition (for off-CPU accounting).
pub fn encode_switch(
    out: &mut Vec<u8>,
    identifier: u64,
    pid: u32,
    tid: u32,
    is_out: bool,
    preempted: bool,
    time: u64,
) {
    let mut misc = 0_u16;
    if is_out {
        misc |= MISC_SWITCH_OUT;
        if preempted {
            misc |= MISC_SWITCH_OUT_PREEMPT;
        }
    }
    let start = push_header(out, RECORD_SWITCH, misc);
    push_sample_id(out, pid, tid, time, identifier, 0);
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_LOST_SAMPLES` drop counter event.
pub fn encode_lost_samples(out: &mut Vec<u8>, identifier: u64, count: u64, time: u64) {
    let start = push_header(out, RECORD_LOST_SAMPLES, 0);
    out.extend_from_slice(&count.to_le_bytes());
    push_sample_id(out, 0, 0, time, identifier, 0);
    let _ = finish_record(out, start);
}

/// Encodes a `RECORD_LOST` ring-overflow counter event.
pub fn encode_lost(out: &mut Vec<u8>, identifier: u64, count: u64, time: u64) {
    let start = push_header(out, RECORD_LOST, 0);
    out.extend_from_slice(&identifier.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    push_sample_id(out, 0, 0, time, identifier, 0);
    let _ = finish_record(out, start);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Pid, Tid};
    use crate::target::perf_decode::{self, Record};

    #[test]
    fn round_trips_aarch64_sample_mmap_comm_switch_and_exit() {
        let mut buf = Vec::new();
        let mut regs = [0_u64; AARCH64_DWARF_REGISTERS.len()];
        for (i, slot) in regs.iter_mut().enumerate() {
            *slot = 0x1000 + i as u64;
        }
        let stack = [0xaa_u8, 0xbb, 0xcc, 0xdd, 0xee];
        encode_comm(&mut buf, 7, 100, 100, b"worker", true, 10);
        encode_mmap2(
            &mut buf,
            7,
            100,
            100,
            0x1_0000_0000,
            0x4000,
            0,
            42,
            true,
            b"/tmp/worker",
            20,
        );
        encode_sample_aarch64(&mut buf, 7, 100, 100, 30, 2, 1_000_000, &regs, &stack);
        encode_switch(&mut buf, 7, 100, 100, true, false, 40);
        encode_switch(&mut buf, 7, 100, 100, false, false, 50);
        encode_lost_samples(&mut buf, 7, 3, 60);
        encode_exit(&mut buf, 7, 100, 100, 70);

        let mut slice = buf.as_slice();
        let mut seen = Vec::new();
        while let Some(res) = perf_decode::next(slice) {
            let (rec, len) = res.expect("valid encoded perf record");
            match rec {
                Record::Comm {
                    pid,
                    tid,
                    name,
                    exec,
                    time,
                } => {
                    assert_eq!(
                        (pid, tid, name, exec, time),
                        (Pid::new(100), Tid::new(100), &b"worker"[..], true, 10)
                    );
                    seen.push("comm");
                }
                Record::Mmap(m) => {
                    assert_eq!(m.start, 0x1_0000_0000);
                    assert_eq!(m.inode, Some(42));
                    assert!(m.executable);
                    assert_eq!(m.path, b"/tmp/worker");
                    seen.push("mmap");
                }
                Record::Sample(s) => {
                    assert_eq!(s.identifier, 7);
                    assert_eq!(s.pid, Pid::new(100));
                    assert_eq!(s.tid, Tid::new(100));
                    assert_eq!(s.period, 1_000_000);
                    assert_eq!(s.registers.len(), 33);
                    assert_eq!(Some(&s.instruction), regs.last());
                    let decoded_regs: Vec<u64> = s.registers.iter().collect();
                    assert_eq!(decoded_regs, regs);
                    assert_eq!(s.stack, &stack);
                    seen.push("sample");
                }
                Record::Switch { out, preempted, .. } => {
                    seen.push(if out && !preempted { "sw_out" } else { "sw_in" });
                }
                Record::Lost { count, .. } => {
                    assert_eq!(count, 3);
                    seen.push("lost");
                }
                Record::Exit { pid, tid, .. } => {
                    assert_eq!((pid, tid), (Pid::new(100), Tid::new(100)));
                    seen.push("exit");
                }
                other => panic!("unexpected record: {other:?}"),
            }
            slice = &slice[len..];
        }
        assert_eq!(
            seen,
            vec!["comm", "mmap", "sample", "sw_out", "sw_in", "lost", "exit"]
        );
    }
}
