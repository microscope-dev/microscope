//! OS-neutral structured sample events for non-`perf_event_open` sampling backends.
//!
//! Emitted directly by macOS Mach suspend-and-copy (and future Windows ETW / BSD
//! backends) so they never serialize fake Linux perf packets solely to decode
//! them back out.

use crate::model::{Pid, Tid};
use crate::target::perf_decode::{AARCH64_DWARF_REGISTERS, Mmap, Record, Sample, Words};

/// Maximum stack slice kept per sample (matches perf's 64 KiB cap).
const MAX_STACK_BYTES: usize = 65_120;

/// Owned sample payload borrowed as [`perf_decode::Sample`] during unwinding
/// and capture recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedSample {
    pub identifier: u64,
    pub pid: Pid,
    pub tid: Tid,
    pub time: u64,
    pub cpu: u32,
    pub period: u64,
    pub kernel: bool,
    pub exact_ip: bool,
    pub instruction: u64,
    registers: [u8; AARCH64_DWARF_REGISTERS.len() * 8],
    registers_len: usize,
    pub stack: Vec<u8>,
    pub stack_asked: u64,
}

impl OwnedSample {
    /// Builds an `AArch64` user-mode sample from 33 DWARF registers
    /// (`x0..x28, fp, lr, sp, pc`) and an optional copied user stack slice.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the fields of a single sampled thread snapshot"
    )]
    #[must_use]
    pub fn aarch64(
        identifier: u64,
        pid: u32,
        tid: u32,
        time: u64,
        cpu: u32,
        period: u64,
        registers: &[u64; AARCH64_DWARF_REGISTERS.len()],
        stack: &[u8],
    ) -> Self {
        let mut raw_regs = [0_u8; AARCH64_DWARF_REGISTERS.len() * 8];
        for (i, &reg) in registers.iter().enumerate() {
            if let Some(slot) = raw_regs.get_mut(i * 8..i * 8 + 8) {
                slot.copy_from_slice(&reg.to_le_bytes());
            }
        }
        let used = stack.len().min(MAX_STACK_BYTES);
        let [.., instruction] = *registers;
        Self {
            identifier,
            pid: Pid::new(pid),
            tid: Tid::new(tid),
            time,
            cpu,
            period,
            kernel: false,
            exact_ip: false,
            instruction,
            registers: raw_regs,
            registers_len: raw_regs.len(),
            stack: stack.get(..used).unwrap_or_default().to_vec(),
            stack_asked: used as u64,
        }
    }

    #[must_use]
    pub fn as_sample(&self) -> Sample<'_> {
        let reg_bytes = self
            .registers
            .get(..self.registers_len)
            .unwrap_or(&self.registers);
        Sample {
            identifier: self.identifier,
            pid: self.pid,
            tid: self.tid,
            time: self.time,
            cpu: self.cpu,
            period: self.period,
            kernel: self.kernel,
            exact_ip: self.exact_ip,
            instruction: self.instruction,
            chain: Words::new(&[]),
            registers: Words::new(reg_bytes),
            stack: &self.stack,
            stack_asked: self.stack_asked,
            ibs_stall_cycles: None,
        }
    }

    #[must_use]
    pub fn register_u64(&self, index: usize) -> Option<u64> {
        let start = index.checked_mul(8)?;
        let end = start.checked_add(8)?;
        let slice = self.registers.get(..self.registers_len)?.get(start..end)?;
        let bytes: [u8; 8] = slice.try_into().ok()?;
        Some(u64::from_le_bytes(bytes))
    }
}

/// Structured OS-neutral profiler event consumed directly by
/// `profiler::record::Processor` without binary perf-packet round-tripping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleEvent {
    Mmap {
        pid: Pid,
        start: u64,
        length: u64,
        file_offset: u64,
        inode: Option<u64>,
        executable: bool,
        path: Vec<u8>,
        time: u64,
    },
    Comm {
        pid: Pid,
        tid: Tid,
        name: Vec<u8>,
        exec: bool,
        time: u64,
    },
    Exit {
        pid: Pid,
        tid: Tid,
        time: u64,
    },
    Fork {
        pid: Pid,
        ppid: Pid,
        tid: Tid,
        ptid: Tid,
        time: u64,
    },
    Lost {
        count: u64,
        time: u64,
    },
    Sample(Box<OwnedSample>),
    Output {
        pid: Pid,
        tid: Tid,
        time: u64,
        cpu: u32,
        data: Vec<u8>,
    },
    Switch {
        pid: Pid,
        tid: Tid,
        time: u64,
        out: bool,
        preempted: bool,
    },
}

impl SampleEvent {
    /// Borrows this structured event as a [`perf_decode::Record`] with zero
    /// parsing or allocation.
    #[must_use]
    pub fn as_record(&self) -> Record<'_> {
        match self {
            Self::Mmap {
                pid,
                start,
                length,
                file_offset,
                inode,
                executable,
                path,
                time,
            } => Record::Mmap(Mmap {
                pid: *pid,
                start: *start,
                length: *length,
                file_offset: *file_offset,
                inode: *inode,
                executable: *executable,
                path,
                time: *time,
            }),
            Self::Comm {
                pid,
                tid,
                name,
                exec,
                time,
            } => Record::Comm {
                pid: *pid,
                tid: *tid,
                name,
                exec: *exec,
                time: *time,
            },
            Self::Exit { pid, tid, time } => Record::Exit {
                pid: *pid,
                tid: *tid,
                time: *time,
            },
            Self::Fork {
                pid,
                ppid,
                tid,
                ptid,
                time,
            } => Record::Fork {
                pid: *pid,
                ppid: *ppid,
                tid: *tid,
                ptid: *ptid,
                time: *time,
            },
            Self::Lost { count, time } => Record::Lost {
                count: *count,
                time: *time,
            },
            Self::Sample(sample) => Record::Sample(sample.as_sample()),
            Self::Output {
                pid,
                tid,
                time,
                cpu,
                data,
            } => Record::Output {
                pid: *pid,
                tid: *tid,
                time: *time,
                cpu: *cpu,
                data,
            },
            Self::Switch {
                pid,
                tid,
                time,
                out,
                preempted,
            } => Record::Switch {
                pid: *pid,
                tid: *tid,
                time: *time,
                out: *out,
                preempted: *preempted,
            },
        }
    }

    /// Approximate heap + inline footprint in bytes for queue memory budgeting.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        let base = size_of::<Self>();
        match self {
            Self::Mmap { path, .. } => base + path.len(),
            Self::Comm { name, .. } => base + name.len(),
            Self::Sample(sample) => base + size_of::<OwnedSample>() + sample.stack.len(),
            Self::Output { data, .. } => base + data.len(),
            Self::Exit { .. } | Self::Fork { .. } | Self::Lost { .. } | Self::Switch { .. } => base,
        }
    }
}

/// One drained batch of profiler records exchanged between a platform sampling
/// backend and `profiler::record::Processor`.
#[derive(Debug)]
pub enum SampleBlock {
    /// Raw Linux `perf_event_open` ring bytes decoded lazily via [`perf_decode`].
    PerfBytes(Vec<u8>),
    /// Structured OS-neutral sample events emitted directly by non-perf samplers.
    Events(Vec<SampleEvent>),
}

impl SampleBlock {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        match self {
            Self::PerfBytes(bytes) => bytes.is_empty(),
            Self::Events(events) => events.is_empty(),
        }
    }

    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::PerfBytes(bytes) => bytes.len(),
            Self::Events(events) => events.iter().map(SampleEvent::approx_bytes).sum(),
        }
    }
}

/// Helper keeping [`perf_decode`] referenced cleanly by callers importing
/// [`SampleEvent`].
#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::perf_decode;

    #[test]
    fn owned_aarch64_sample_borrows_registers_and_stack() {
        let mut regs = [0_u64; AARCH64_DWARF_REGISTERS.len()];
        for (i, slot) in regs.iter_mut().enumerate() {
            *slot = 0x1000 + i as u64;
        }
        let stack = [0xaa_u8, 0xbb, 0xcc, 0xdd, 0xee];
        let event = SampleEvent::Sample(Box::new(OwnedSample::aarch64(
            7, 100, 100, 30, 2, 1_000_000, &regs, &stack,
        )));
        let perf_decode::Record::Sample(s) = event.as_record() else {
            panic!("expected sample record");
        };
        assert_eq!(
            (s.identifier, s.pid, s.tid, s.period, s.registers.len()),
            (7, Pid::new(100), Tid::new(100), 1_000_000, 33)
        );
        assert_eq!(Some(&s.instruction), regs.last());
        assert_eq!(s.registers.iter().collect::<Vec<_>>(), regs);
        assert_eq!(s.stack, &stack);
    }

    #[test]
    fn non_sample_events_borrow_directly_as_perf_decode_records() {
        let events = vec![
            SampleEvent::Comm {
                pid: Pid::new(100),
                tid: Tid::new(100),
                name: b"worker".to_vec(),
                exec: true,
                time: 10,
            },
            SampleEvent::Mmap {
                pid: Pid::new(100),
                start: 0x1_0000_0000,
                length: 0x4000,
                file_offset: 0,
                inode: Some(42),
                executable: true,
                path: b"/tmp/worker".to_vec(),
                time: 20,
            },
            SampleEvent::Output {
                pid: Pid::new(100),
                tid: Tid::new(100),
                time: 31,
                cpu: 2,
                data: vec![1, 2, 3, 4],
            },
            SampleEvent::Switch {
                pid: Pid::new(100),
                tid: Tid::new(100),
                time: 40,
                out: true,
                preempted: false,
            },
            SampleEvent::Lost { count: 3, time: 60 },
            SampleEvent::Exit {
                pid: Pid::new(100),
                tid: Tid::new(100),
                time: 70,
            },
        ];

        let mut seen = Vec::new();
        for event in &events {
            match event.as_record() {
                perf_decode::Record::Comm {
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
                perf_decode::Record::Mmap(m) => {
                    assert_eq!(
                        (m.start, m.inode, m.executable, m.path),
                        (0x1_0000_0000, Some(42), true, &b"/tmp/worker"[..])
                    );
                    seen.push("mmap");
                }
                perf_decode::Record::Output { data, .. } => {
                    assert_eq!(data, &[1, 2, 3, 4]);
                    seen.push("output");
                }
                perf_decode::Record::Switch { out, preempted, .. } => {
                    assert!(out && !preempted);
                    seen.push("switch");
                }
                perf_decode::Record::Lost { count, .. } => {
                    assert_eq!(count, 3);
                    seen.push("lost");
                }
                perf_decode::Record::Exit { pid, tid, .. } => {
                    assert_eq!((pid, tid), (Pid::new(100), Tid::new(100)));
                    seen.push("exit");
                }
                other => panic!("unexpected record: {other:?}"),
            }
        }
        assert_eq!(seen, ["comm", "mmap", "output", "switch", "lost", "exit"]);
    }
}
