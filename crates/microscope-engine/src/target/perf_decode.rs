use crate::Architecture;
use crate::model::{Pid, Tid};
use crate::unwind::DwarfRegister;

pub mod sample {
    pub const IP: u64 = 1 << 0;
    pub const TID: u64 = 1 << 1;
    pub const TIME: u64 = 1 << 2;
    pub const CALLCHAIN: u64 = 1 << 5;
    pub const CPU: u64 = 1 << 7;
    pub const PERIOD: u64 = 1 << 8;
    pub const RAW: u64 = 1 << 10;
    pub const REGS_USER: u64 = 1 << 12;
    pub const STACK_USER: u64 = 1 << 13;
    pub const IDENTIFIER: u64 = 1 << 16;
}

pub const SAMPLE_TYPE: u64 = sample::IDENTIFIER
    | sample::IP
    | sample::TID
    | sample::TIME
    | sample::CPU
    | sample::PERIOD
    | sample::CALLCHAIN
    | sample::REGS_USER
    | sample::STACK_USER;

pub const SAMPLE_ID_TYPE: u64 = sample::IDENTIFIER | sample::TID | sample::TIME | sample::CPU;

const SAMPLE_ID: usize = 32;

pub const REGISTERS: u64 = 0x3ff | (0xff << 16);

pub const DWARF_REGISTERS: [DwarfRegister; 18] =
    DwarfRegister::each([0, 3, 2, 1, 4, 5, 6, 7, 16, 49, 8, 9, 10, 11, 12, 13, 14, 15]);

pub const ABI_AARCH64: u64 = 3;

const fn register_word_count(abi: u64) -> u64 {
    match abi {
        0 => 0,
        ABI_AARCH64 => AARCH64_DWARF_REGISTERS.len() as u64,
        _ => REGISTERS.count_ones() as u64,
    }
}

pub const AARCH64_DWARF_REGISTERS: [DwarfRegister; 33] = DwarfRegister::each([
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32,
]);

#[must_use]
pub const fn dwarf_registers(arch: Architecture) -> &'static [DwarfRegister] {
    match arch {
        Architecture::X86_64 => &DWARF_REGISTERS,
        Architecture::Aarch64 => &AARCH64_DWARF_REGISTERS,
    }
}

pub const DWARF_FLAGS: DwarfRegister = DwarfRegister::new(49);

const RECORD_MMAP2: u32 = 10;
const RECORD_COMM: u32 = 3;
const RECORD_EXIT: u32 = 4;
const RECORD_FORK: u32 = 7;
const RECORD_LOST: u32 = 2;
const RECORD_THROTTLE: u32 = 5;
const RECORD_SAMPLE: u32 = 9;
const RECORD_LOST_SAMPLES: u32 = 13;
const RECORD_SWITCH: u32 = 14;
const MISC_COMM_EXEC: u16 = 1 << 13;
const MISC_SWITCH_OUT: u16 = 1 << 13;
const MISC_SWITCH_OUT_PREEMPT: u16 = 1 << 14;
const MISC_MMAP_BUILD_ID: u16 = 1 << 14;
const MISC_EXACT_IP: u16 = 1 << 14;
const MISC_CPUMODE_MASK: u16 = 7;
const MISC_KERNEL: u16 = 1;

const CONTEXT_MAX: u64 = (-4095_i64).cast_unsigned();
const CONTEXT_USER: u64 = (-512_i64).cast_unsigned();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Words<'a>(&'a [u8]);

impl<'a> Words<'a> {
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len() / 8
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(self) -> impl Iterator<Item = u64> + 'a {
        self.0
            .as_chunks::<8>()
            .0
            .iter()
            .map(|word| u64::from_le_bytes(*word))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample<'a> {
    pub identifier: u64,
    pub pid: Pid,
    pub tid: Tid,
    pub time: u64,
    pub cpu: u32,
    pub period: u64,
    pub kernel: bool,

    /// Whether `instruction` is the one that raised the event, not the one it interrupted.
    pub exact_ip: bool,
    pub instruction: u64,

    pub chain: Words<'a>,

    /// For an exact sample, usually from when it interrupted the thread, after `instruction`.
    pub registers: Words<'a>,

    pub stack: &'a [u8],

    pub stack_asked: u64,

    /// AMD IBS `IbsTagToRetCtr - IbsCompToRetCtr` stall cycles from `PERF_SAMPLE_RAW`.
    pub ibs_stall_cycles: Option<u64>,
}

impl Sample<'_> {
    /// The user instruction a precise event tagged.
    #[must_use]
    pub fn tagged(&self) -> Option<u64> {
        (self.exact_ip && !self.kernel).then_some(self.instruction)
    }

    /// Yields only userspace return addresses from `PERF_SAMPLE_CALLCHAIN`, switching mode at
    /// kernel context-marker sentinels (`>= CONTEXT_MAX`).
    pub fn user_chain(&self) -> impl Iterator<Item = u64> + '_ {
        let mut user = !self.kernel;
        self.chain.iter().filter(move |address| {
            if *address >= CONTEXT_MAX {
                user = *address == CONTEXT_USER;
                false
            } else {
                user
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mmap<'a> {
    pub pid: Pid,
    pub start: u64,
    pub length: u64,
    pub file_offset: u64,

    pub inode: Option<u64>,
    pub executable: bool,
    pub path: &'a [u8],
    pub time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record<'a> {
    Sample(Sample<'a>),

    Output {
        pid: Pid,
        tid: Tid,
        time: u64,
        cpu: u32,
        data: &'a [u8],
    },
    Mmap(Mmap<'a>),

    Comm {
        pid: Pid,
        tid: Tid,
        name: &'a [u8],
        exec: bool,
        time: u64,
    },
    Fork {
        pid: Pid,
        ppid: Pid,
        tid: Tid,

        ptid: Tid,
        time: u64,
    },
    Exit {
        pid: Pid,
        tid: Tid,
        time: u64,
    },

    Lost {
        count: u64,
        time: u64,
    },
    Throttle {
        time: u64,
    },

    Switch {
        pid: Pid,
        tid: Tid,
        out: bool,
        preempted: bool,
        time: u64,
    },

    Other {
        time: Option<u64>,
    },
}

impl Record<'_> {
    #[must_use]
    pub const fn time(&self) -> Option<u64> {
        match self {
            Self::Sample(sample) => Some(sample.time),
            Self::Mmap(mmap) => Some(mmap.time),
            Self::Output { time, .. }
            | Self::Comm { time, .. }
            | Self::Fork { time, .. }
            | Self::Exit { time, .. }
            | Self::Lost { time, .. }
            | Self::Switch { time, .. }
            | Self::Throttle { time } => Some(*time),
            Self::Other { time } => *time,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;

struct Fields<'a> {
    bytes: &'a [u8],
}

impl<'a> Fields<'a> {
    const fn take(&mut self, length: usize) -> Result<&'a [u8], Malformed> {
        if length > self.bytes.len() {
            return Err(Malformed);
        }

        let (taken, rest) = self.bytes.split_at(length);
        self.bytes = rest;
        Ok(taken)
    }

    fn u64(&mut self) -> Result<u64, Malformed> {
        let word = self.take(8)?;
        Ok(u64::from_le_bytes(word.try_into().map_err(|_| Malformed)?))
    }

    fn pair(&mut self) -> Result<(u32, u32), Malformed> {
        let word = self.take(8)?;
        let (low, high) = word.split_at(4);
        Ok((
            u32::from_le_bytes(low.try_into().map_err(|_| Malformed)?),
            u32::from_le_bytes(high.try_into().map_err(|_| Malformed)?),
        ))
    }

    fn words(&mut self, count: u64) -> Result<Words<'a>, Malformed> {
        let length = usize::try_from(count)
            .ok()
            .and_then(|count| count.checked_mul(8))
            .ok_or(Malformed)?;
        Ok(Words(self.take(length)?))
    }
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Malformed> {
    bytes
        .get(offset..)
        .and_then(<[u8]>::first_chunk::<N>)
        .copied()
        .ok_or(Malformed)
}

#[must_use]
pub fn next(bytes: &[u8]) -> Option<Result<(Record<'_>, usize), Malformed>> {
    next_of(bytes, &[])
}

#[must_use]
pub fn next_of<'a>(
    bytes: &'a [u8],
    outputs: &[u64],
) -> Option<Result<(Record<'a>, usize), Malformed>> {
    next_with_period(bytes, outputs, None)
}

/// Period fallback for sample records whose `perf_event_attr.sample_type`
/// omits `PERF_SAMPLE_PERIOD` (hardware breakpoints and fixed-period software
/// events such as `page-faults` with `period > 1`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FixedPeriods<'a> {
    /// Fixed period for the primary event stream (`event == 0`), if it omits
    /// `PERF_SAMPLE_PERIOD`.
    pub primary: Option<u64>,
    /// Per-identifier overrides for multiplexed extra events (`event >= 1`):
    /// `Some(p)` when that event omits `PERF_SAMPLE_PERIOD`, `None` when it
    /// carries `PERF_SAMPLE_PERIOD` in each sample record.
    pub by_id: &'a [(u64, Option<u64>)],
}

impl FixedPeriods<'_> {
    pub const NONE: Self = Self {
        primary: None,
        by_id: &[],
    };

    #[inline]
    fn for_id(self, id: u64) -> Option<u64> {
        for &(event_id, period) in self.by_id {
            if event_id == id {
                return period;
            }
        }
        self.primary
    }
}

#[must_use]
pub fn next_with_period<'a>(
    bytes: &'a [u8],
    outputs: &[u64],
    period: Option<u64>,
) -> Option<Result<(Record<'a>, usize), Malformed>> {
    next_with_options(
        bytes,
        outputs,
        &[],
        FixedPeriods {
            primary: period,
            by_id: &[],
        },
    )
}

#[must_use]
pub fn next_with_options<'a>(
    bytes: &'a [u8],
    outputs: &[u64],
    raw_ids: &[u64],
    periods: FixedPeriods<'_>,
) -> Option<Result<(Record<'a>, usize), Malformed>> {
    if bytes.is_empty() {
        return None;
    }

    if bytes.len() < 8 {
        return Some(Err(Malformed));
    }

    let Some(&[k0, k1, k2, k3, m0, m1, s0, s1]) = bytes.first_chunk::<8>() else {
        return Some(Err(Malformed));
    };

    let kind = u32::from_le_bytes([k0, k1, k2, k3]);
    let misc = u16::from_le_bytes([m0, m1]);
    let size = usize::from(u16::from_le_bytes([s0, s1]));
    let Some(body) = bytes.get(8..size) else {
        return Some(Err(Malformed));
    };

    Some(decode(kind, misc, body, outputs, raw_ids, periods).map(|record| (record, size)))
}

fn decode<'a>(
    kind: u32,
    misc: u16,
    body: &'a [u8],
    outputs: &[u64],
    raw_ids: &[u64],
    periods: FixedPeriods<'_>,
) -> Result<Record<'a>, Malformed> {
    if kind == RECORD_SAMPLE {
        let identifier = u64::from_le_bytes(field(body, 0)?);
        if outputs.contains(&identifier) {
            return decode_output(body);
        }

        return decode_sample(
            body,
            misc & MISC_CPUMODE_MASK == MISC_KERNEL,
            misc & MISC_EXACT_IP != 0,
            raw_ids.contains(&identifier),
            periods.for_id(identifier),
        )
        .map(Record::Sample);
    }

    let Some(split) = body.len().checked_sub(SAMPLE_ID) else {
        return Ok(Record::Other { time: None });
    };

    let (body, id) = body.split_at(split);
    let time = u64::from_le_bytes(field(id, 8)?);
    let mut fields = Fields { bytes: body };

    Ok(match kind {
        RECORD_MMAP2 => {
            let (pid, _tid) = fields.pair()?;
            let start = fields.u64()?;
            let length = fields.u64()?;
            let file_offset = fields.u64()?;
            let device = fields.take(24)?;
            let inode = if misc & MISC_MMAP_BUILD_ID == 0 {
                Some(u64::from_le_bytes(field(device, 8)?))
            } else {
                None
            };

            let (protection, _flags) = fields.pair()?;
            let path = fields.bytes;
            let path = path.split(|byte| *byte == 0).next().unwrap_or(path);

            Record::Mmap(Mmap {
                pid: Pid::new(pid),
                start,
                length,
                file_offset,
                inode,
                executable: protection & 4 != 0,
                path,
                time,
            })
        }
        RECORD_COMM => {
            let (pid, tid) = fields.pair()?;
            let name = fields.bytes;
            let name = name.split(|byte| *byte == 0).next().unwrap_or(name);

            Record::Comm {
                pid: Pid::new(pid),
                tid: Tid::new(tid),
                name,
                exec: misc & MISC_COMM_EXEC != 0,
                time,
            }
        }
        RECORD_FORK | RECORD_EXIT => {
            let (pid, parent) = fields.pair()?;
            let (tid, parent_tid) = fields.pair()?;
            let (pid, tid) = (Pid::new(pid), Tid::new(tid));

            if kind == RECORD_FORK {
                Record::Fork {
                    pid,
                    ppid: Pid::new(parent),
                    tid,
                    ptid: Tid::new(parent_tid),
                    time,
                }
            } else {
                Record::Exit { pid, tid, time }
            }
        }
        RECORD_LOST => {
            let _id = fields.u64()?;
            Record::Lost {
                count: fields.u64()?,
                time,
            }
        }
        RECORD_LOST_SAMPLES => Record::Lost {
            count: fields.u64()?,
            time,
        },
        RECORD_THROTTLE => Record::Throttle { time },
        RECORD_SWITCH => Record::Switch {
            pid: Pid::new(u32::from_le_bytes(field(id, 0)?)),
            tid: Tid::new(u32::from_le_bytes(field(id, 4)?)),
            out: misc & MISC_SWITCH_OUT != 0,
            preempted: misc & MISC_SWITCH_OUT_PREEMPT != 0,
            time,
        },
        _ => Record::Other { time: Some(time) },
    })
}

/// Extracts tag-to-complete latency (`IbsTagToRetCtr - IbsCompToRetCtr`) from
/// an AMD `ibs_op` `PERF_SAMPLE_RAW` payload (`arch/x86/events/amd/ibs.c`):
/// 4-byte alignment pad, `op_ctl` (+4), `op_rip` (+12), `op_data` (+20).
fn parse_ibs_op_stall_cycles(raw: &[u8]) -> Option<u64> {
    let op_data = u64::from_le_bytes(field(raw, 20).ok()?);
    let comp_to_ret = op_data & 0xffff;
    let tag_to_ret = (op_data >> 16) & 0xffff;
    Some(tag_to_ret.saturating_sub(comp_to_ret))
}

fn decode_sample(
    body: &[u8],
    kernel: bool,
    exact_ip: bool,
    has_raw: bool,
    period: Option<u64>,
) -> Result<Sample<'_>, Malformed> {
    let mut fields = Fields { bytes: body };
    let identifier = fields.u64()?;
    let instruction = fields.u64()?;
    let (pid, tid) = fields.pair()?;
    let time = fields.u64()?;
    let (cpu, _) = fields.pair()?;
    let period = match period {
        Some(period) => period,
        None => fields.u64()?,
    };
    let chain_length = fields.u64()?;
    let chain = fields.words(chain_length)?;
    let ibs_stall_cycles = if has_raw {
        let raw_size = u32::from_le_bytes(fields.take(4)?.try_into().map_err(|_| Malformed)?);
        let raw = fields.take(usize::try_from(raw_size).map_err(|_| Malformed)?)?;
        exact_ip.then(|| parse_ibs_op_stall_cycles(raw)).flatten()
    } else {
        None
    };
    let abi = fields.u64()?;
    let reg_words = register_word_count(abi);
    let registers = if reg_words == 0 {
        Words(&[])
    } else {
        fields.words(reg_words)?
    };

    let size = fields.u64()?;
    let stack = if size == 0 {
        &[][..]
    } else {
        let data = fields.take(usize::try_from(size).map_err(|_| Malformed)?)?;
        let used = usize::try_from(fields.u64()?).map_err(|_| Malformed)?;
        data.get(..used).ok_or(Malformed)?
    };

    Ok(Sample {
        identifier,
        pid: Pid::new(pid),
        tid: Tid::new(tid),
        time,
        cpu,
        period,
        kernel,
        exact_ip,
        instruction,
        chain,
        registers,
        stack,
        stack_asked: size,
        ibs_stall_cycles,
    })
}

/// Which records to shorten the stacks of, and how.
#[derive(Debug, Clone, Copy)]
pub struct Shorten<'a> {
    pub sampling: &'a [u64],
    pub raw_ids: &'a [u64],

    /// Events that carry what BPF wrote, and what shortens that if it holds a stack.
    pub outputs: &'a [u64],
    pub output: fn(&[u8], usize, &mut Vec<u8>) -> bool,
    pub keep: usize,
}

/// Rewrites stack copies down to `keep` bytes under backpressure while keeping record
/// framing valid and passing all other records through verbatim.
pub fn shorten_stacks(bytes: &[u8], shorten: &Shorten<'_>, out: &mut Vec<u8>) -> u64 {
    let &Shorten {
        sampling,
        raw_ids,
        keep,
        ..
    } = shorten;
    debug_assert!(
        keep > 0 && keep.is_multiple_of(8),
        "shortening stacks to {keep} bytes, not a positive multiple of 8"
    );

    let mut shortened = 0;
    let mut rest = bytes;
    while let Some(header) = rest.first_chunk::<8>() {
        let size = usize::from(u16::from_le_bytes([header[6], header[7]]));
        let Some((record, after)) = rest.split_at_checked(size).filter(|_| size >= 8) else {
            break;
        };

        rest = after;
        let kind = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let short = (kind == RECORD_SAMPLE)
            .then(|| short_sample(record, sampling, raw_ids, keep))
            .flatten();
        if let Some((stack, end)) = short {
            let used = field(record, end - 8).map_or(0, u64::from_le_bytes);
            let length = stack + 8 + keep + 8 + (record.len() - end);
            let pieces = (
                u16::try_from(length).ok(),
                record.get(8..stack),
                record.get(stack + 8..stack + 8 + keep),
                record.get(end..),
            );
            let (Some(length), Some(fields), Some(kept), Some(after_stack)) = pieces else {
                out.extend_from_slice(record);
                continue;
            };
            out.extend_from_slice(&header[..6]);
            out.extend_from_slice(&length.to_le_bytes());
            out.extend_from_slice(fields);
            out.extend_from_slice(&(keep as u64).to_le_bytes());
            out.extend_from_slice(kept);
            out.extend_from_slice(&used.min(keep as u64).to_le_bytes());
            out.extend_from_slice(after_stack);
            shortened += 1;
        } else if kind == RECORD_SAMPLE && short_output(record, shorten, out) {
            shortened += 1;
        } else {
            out.extend_from_slice(record);
        }
    }

    out.extend_from_slice(rest);
    shortened
}

fn short_output(record: &[u8], shorten: &Shorten<'_>, out: &mut Vec<u8>) -> bool {
    /// The header, identifier, thread, time and CPU.
    const FIELDS: usize = 8 * 5;

    let written = field(record, 8)
        .map(u64::from_le_bytes)
        .is_ok_and(|identifier| shorten.outputs.contains(&identifier));
    let Some((fields, Ok(Record::Output { data, .. }))) = written
        .then(|| Some((record.get(..FIELDS)?, decode_output(record.get(8..)?))))
        .flatten()
    else {
        return false;
    };

    let start = out.len();
    out.extend_from_slice(fields);
    out.extend_from_slice(&[0; 4]);
    if !(shorten.output)(data, shorten.keep, out) {
        out.truncate(start);
        return false;
    }

    // perf counts the padding to a whole word as part of what was written.
    out.resize(start + (out.len() - start).next_multiple_of(8), 0);
    let length = out.len() - start;
    if length > record.len() {
        out.truncate(start);
        return false;
    }
    let mut set = |at: usize, bytes: &[u8]| {
        if let Some(field) = out.get_mut(start + at..start + at + bytes.len()) {
            field.copy_from_slice(bytes);
        }
    };
    if let (Ok(length), Ok(size)) = (u16::try_from(length), u32::try_from(length - FIELDS - 4)) {
        set(6, &length.to_le_bytes());
        set(FIELDS, &size.to_le_bytes());
    }
    true
}

fn short_sample(
    record: &[u8],
    sampling: &[u64],
    raw_ids: &[u64],
    keep: usize,
) -> Option<(usize, usize)> {
    let word = |at: usize| field(record, at).ok().map(u64::from_le_bytes);
    let identifier = word(8)?;
    if !sampling.contains(&identifier) {
        return None;
    }

    let chain: usize = 8 + 8 * 6;
    let words = |count: u64| usize::try_from(count).ok()?.checked_mul(8);
    let mut next = (chain + 8).checked_add(words(word(chain)?)?)?;
    if raw_ids.contains(&identifier) {
        let raw_size = u32::from_le_bytes(field(record, next).ok()?);
        next = next
            .checked_add(4)?
            .checked_add(usize::try_from(raw_size).ok()?)?;
    }
    let abi = next;
    let registers = words(register_word_count(word(abi)?))?;
    let stack = abi + 8 + registers;
    let size = usize::try_from(word(stack)?).ok()?;
    let end = stack.checked_add(size)?.checked_add(16)?;
    (size > keep && end <= record.len()).then_some((stack, end))
}

fn decode_output(body: &[u8]) -> Result<Record<'_>, Malformed> {
    let mut fields = Fields { bytes: body };
    let _identifier = fields.u64()?;
    let (pid, tid) = fields.pair()?;
    let time = fields.u64()?;
    let (cpu, _) = fields.pair()?;
    let size = fields.take(4)?;
    let size = u32::from_le_bytes(size.try_into().map_err(|_| Malformed)?);
    let data = fields.take(usize::try_from(size).map_err(|_| Malformed)?)?;

    Ok(Record::Output {
        pid: Pid::new(pid),
        tid: Tid::new(tid),
        time,
        cpu,
        data,
    })
}

pub fn fuzz(data: &[u8]) {
    let mut offset = 0;

    while let Some(Ok((record, length))) = data.get(offset..).and_then(|rest| next_of(rest, &[7])) {
        if let Record::Sample(sample) = record {
            let _ = sample.user_chain().count() + sample.registers.iter().count();
        }

        let _ = record.time();
        offset += length;
    }

    let shorten = Shorten {
        sampling: &[1],
        raw_ids: &[2],
        outputs: &[7],
        output: |data, keep, out| {
            let kept = data.get(..keep);
            out.extend_from_slice(kept.unwrap_or_default());
            kept.is_some()
        },
        keep: 16,
    };
    let mut out = Vec::new();
    shorten_stacks(data, &shorten, &mut out);
    debug_assert!(out.len() <= data.len(), "shortening grew what it was given");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_callchain_addresses_never_enter_the_user_walk() {
        let mut rest = Vec::new();
        for word in [
            1000_u64,
            5,
            (-128_i64).cast_unsigned(),
            0xffff_ffff_8100_0000,
            (-512_i64).cast_unsigned(),
            0x0040_1000,
            0x0040_2000,
            0,
            0,
        ] {
            rest.extend_from_slice(&word.to_le_bytes());
        }
        let bytes = sample_record(1, &rest);
        let Some(Ok((Record::Sample(sample), _))) = next(&bytes) else {
            panic!("sample");
        };
        assert_eq!(
            sample.user_chain().collect::<Vec<_>>(),
            [0x0040_1000, 0x0040_2000]
        );
    }

    const INSTRUCTION: u64 = 0x0040_1230;

    /// Unlike an output event's record, a sample's has an instruction after its identifier.
    fn sample_record(identifier: u64, rest: &[u8]) -> Vec<u8> {
        let mut record = output_record(identifier, rest);
        record.splice(16..16, INSTRUCTION.to_le_bytes());
        let length = u16::try_from(record.len()).expect("small");
        record[6..8].copy_from_slice(&length.to_le_bytes());
        record
    }

    fn output_record(identifier: u64, rest: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&identifier.to_le_bytes());
        body.extend_from_slice(&7_u32.to_le_bytes());
        body.extend_from_slice(&8_u32.to_le_bytes());
        body.extend_from_slice(&1000_u64.to_le_bytes());
        body.extend_from_slice(&3_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(rest);
        let mut record = Vec::new();
        record.extend_from_slice(&RECORD_SAMPLE.to_le_bytes());
        record.extend_from_slice(&0_u16.to_le_bytes());
        record.extend_from_slice(&u16::try_from(8 + body.len()).expect("small").to_le_bytes());
        record.extend_from_slice(&body);
        record
    }

    #[test]
    fn an_output_events_records_are_told_from_samples_by_their_identifier() {
        let mut raw = 4_u32.to_le_bytes().to_vec();
        raw.extend_from_slice(b"abcd");
        let record = output_record(42, &raw);
        let Some(Ok((
            Record::Output {
                pid,
                tid,
                time,
                cpu,
                data,
            },
            length,
        ))) = next_of(&record, &[41, 42])
        else {
            panic!("an output record");
        };

        assert_eq!(length, record.len());
        assert_eq!((pid.get(), tid.get(), time, cpu), (7, 8, 1000, 3));
        assert_eq!(data, b"abcd");

        assert!(!matches!(
            next(&record),
            Some(Ok((Record::Output { .. }, _)))
        ));

        let mut overrun = 9_u32.to_le_bytes().to_vec();
        overrun.extend_from_slice(b"abcd");
        assert_eq!(
            next_of(&output_record(42, &overrun), &[42]),
            Some(Err(Malformed))
        );
    }

    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Model {
        Sample {
            identifier: u64,
            misc: u16,
            fields: [u64; 5],
            chain: Vec<u64>,
            registers: Option<Vec<u64>>,
            stack: Vec<u8>,
            used: u64,
        },
        Other {
            kind: u32,
            body: Vec<u8>,
        },
    }

    impl Model {
        fn encode(&self) -> Vec<u8> {
            let mut body = Vec::new();
            let mut word = |value: u64| body.extend_from_slice(&value.to_le_bytes());
            let (kind, misc) = match self {
                Self::Sample {
                    identifier,
                    misc,
                    fields,
                    chain,
                    registers,
                    stack,
                    used,
                } => {
                    word(*identifier);
                    fields.iter().copied().for_each(&mut word);
                    word(chain.len() as u64);
                    chain.iter().copied().for_each(&mut word);
                    match registers {
                        Some(registers) => {
                            word(2);
                            registers.iter().copied().for_each(&mut word);
                        }
                        None => word(0),
                    }
                    word(stack.len() as u64);
                    if !stack.is_empty() {
                        body.extend_from_slice(stack);
                        body.extend_from_slice(&used.to_le_bytes());
                    }
                    (RECORD_SAMPLE, *misc)
                }
                Self::Other { kind, body: other } => {
                    body.extend_from_slice(other);
                    (*kind, 0)
                }
            };

            let mut record = kind.to_le_bytes().to_vec();
            record.extend_from_slice(&misc.to_le_bytes());
            record.extend_from_slice(&u16::try_from(8 + body.len()).unwrap().to_le_bytes());
            record.extend_from_slice(&body);
            record
        }

        fn shortened(&self, keep: usize) -> Option<Self> {
            let Self::Sample {
                identifier: SAMPLING,
                stack,
                used,
                ..
            } = self
            else {
                return None;
            };
            if stack.len() <= keep {
                return None;
            }

            let mut short = self.clone();
            if let Self::Sample {
                stack: short_stack,
                used: short_used,
                ..
            } = &mut short
            {
                *short_stack = stack[..keep].to_vec();
                *short_used = (*used).min(keep as u64);
            }
            Some(short)
        }
    }

    const SAMPLING: u64 = 1;

    fn only_samples<'a>(sampling: &'a [u64], raw_ids: &'a [u64], keep: usize) -> Shorten<'a> {
        Shorten {
            sampling,
            raw_ids,
            outputs: &[],
            output: |_, _, _| false,
            keep,
        }
    }

    #[test]
    fn a_sample_with_an_impossible_length_is_left_as_it_is() {
        let shorten = only_samples(&[7], &[], 8);
        let absurd = u64::MAX - 7;
        for body in [
            [0, absurd, 0, 0, 0],
            [0, 0, 0, absurd, 0],
            [0, 0, 0, u64::MAX, 0],
        ] {
            let body: Vec<u8> = body.iter().flat_map(|word| word.to_le_bytes()).collect();
            let record = sample_record(7, &body);
            let mut out = Vec::new();
            assert_eq!(shorten_stacks(&record, &shorten, &mut out), 0);
            assert_eq!(out, record);
        }
    }

    #[test]
    fn what_bpf_wrote_is_shortened_and_framed_again() {
        let shorten = Shorten {
            outputs: &[42],
            output: |data, keep, out| {
                let long = data.len() > keep;
                if long {
                    out.extend_from_slice(&data[..keep]);
                }
                long
            },
            ..only_samples(&[7], &[], 8)
        };
        let raw = |data: &[u8]| {
            let mut raw = u32::try_from(data.len()).unwrap().to_le_bytes().to_vec();
            raw.extend_from_slice(data);
            raw
        };
        let long = output_record(42, &raw(b"abcdefghijklmnopqrst"));
        let stream = [
            long.clone(),
            output_record(42, &raw(b"abcd")),
            output_record(41, &raw(b"abcdefghijklmnopqrst")),
        ];

        let mut out = Vec::new();
        assert_eq!(shorten_stacks(&stream.concat(), &shorten, &mut out), 1);
        let Some(Ok((Record::Output { data, time, .. }, length))) = next_of(&out, &[42]) else {
            panic!("an output record");
        };
        assert_eq!((&data[..8], time), (b"abcdefgh".as_slice(), 1000));
        assert!(length < long.len() && length.is_multiple_of(8), "{length}");
        assert_eq!(out[length..], stream[1..].concat());

        // perf pads every record to whole words. Padding one that is not must not grow it.
        let grows = Shorten {
            output: |data, _, out| {
                out.extend_from_slice(data);
                true
            },
            ..shorten
        };
        let unpadded = output_record(42, &raw(b"abcde"));
        let mut out = Vec::new();
        assert_eq!(shorten_stacks(&unpadded, &grows, &mut out), 0);
        assert_eq!(out, unpadded);
    }

    fn record() -> impl Strategy<Value = Model> {
        let stack = (0..=8_usize).prop_flat_map(|words| {
            let length = 8 * words;
            (
                prop::collection::vec(any::<u8>(), length),
                0..=length as u64,
            )
        });
        let sample = (
            prop_oneof![3 => Just(SAMPLING), 1 => Just(2_u64)],
            prop_oneof![Just(0_u16), Just(MISC_KERNEL)],
            any::<[u64; 5]>(),
            prop::collection::vec(any::<u64>(), 0..3),
            prop::option::of(prop::collection::vec(any::<u64>(), 18)),
            stack,
        )
            .prop_map(
                |(identifier, misc, fields, chain, registers, (stack, used))| Model::Sample {
                    identifier,
                    misc,
                    fields,
                    chain,
                    registers,
                    stack,
                    used,
                },
            );
        let other = (
            prop::sample::select(vec![RECORD_THROTTLE, RECORD_SWITCH, 77]),
            (0..=6_usize).prop_flat_map(|words| prop::collection::vec(any::<u8>(), 8 * words)),
        )
            .prop_map(|(kind, body)| Model::Other { kind, body });
        prop_oneof![3 => sample, 1 => other]
    }

    proptest::proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Shortening rewrites each listed sample whose copy is longer
        /// than `keep` to the record it would be had it asked for `keep`
        /// bytes, and copies every other record, and a record cut short
        /// with all that follows it, as they are.
        #[test]
        fn shortening_rewrites_only_long_listed_samples(
            (records, keep, cut) in (
                prop::collection::vec(record(), 0..6),
                (1..=8_usize).prop_map(|words| 8 * words),
                any::<prop::sample::Index>(),
            )
        ) {
            let encoded = records.iter().map(Model::encode).collect::<Vec<_>>();
            let stream = encoded.concat();
            let cut = cut.index(stream.len() + 1);
            let bytes = &stream[..cut];

            let mut out = Vec::new();
            let shortened = shorten_stacks(bytes, &only_samples(&[SAMPLING], &[], keep), &mut out);

            let mut expected = Vec::new();
            let mut count = 0;
            let mut offset = 0;
            for (model, record) in records.iter().zip(&encoded) {
                if offset + record.len() > cut {
                    break;
                }
                offset += record.len();
                match model.shortened(keep) {
                    Some(short) => {
                        expected.extend_from_slice(&short.encode());
                        count += 1;
                    }
                    None => expected.extend_from_slice(record),
                }
            }
            expected.extend_from_slice(&bytes[offset..]);

            prop_assert_eq!(&out, &expected);
            prop_assert_eq!(shortened, count);

            let mut rest = &out[..out.len() - (cut - offset)];
            while !rest.is_empty() {
                let (_, length) = next(rest).expect("a record").expect("a whole record");
                rest = &rest[length..];
            }
        }
    }

    #[test]
    fn ibs_raw_sample_decodes_tag_to_complete_latency_and_survives_stack_shortening() {
        let mut raw_ibs = vec![0u8; 68];
        // op_data at offset 20: comp_to_ret = 120 (0x78), tag_to_ret = 4120 -> stall = 4000
        let op_data: u64 = (4120_u64 << 16) | 0x0078_u64;
        raw_ibs[20..28].copy_from_slice(&op_data.to_le_bytes());

        let mut rest = Vec::new();
        rest.extend_from_slice(&500_000_u64.to_le_bytes()); // period
        rest.extend_from_slice(&1_u64.to_le_bytes()); // chain len
        rest.extend_from_slice(&0x0040_1234_u64.to_le_bytes()); // chain[0]
        rest.extend_from_slice(&u32::try_from(raw_ibs.len()).unwrap().to_le_bytes());
        rest.extend_from_slice(&raw_ibs);
        rest.extend_from_slice(&0_u64.to_le_bytes()); // abi = 0
        rest.extend_from_slice(&32_u64.to_le_bytes()); // stack size = 32
        rest.extend_from_slice(&[0xab; 32]); // stack bytes
        rest.extend_from_slice(&32_u64.to_le_bytes()); // dyn_size = 32

        let mut exact_record = sample_record(99, &rest);
        exact_record[4..6].copy_from_slice(&MISC_EXACT_IP.to_le_bytes());

        let Some(Ok((Record::Sample(sample), len))) =
            next_with_options(&exact_record, &[], &[99], FixedPeriods::NONE)
        else {
            panic!("ibs sample");
        };
        assert_eq!(len, exact_record.len());
        assert!(sample.exact_ip);
        assert_eq!(sample.tagged(), Some(INSTRUCTION));
        assert_eq!(sample.ibs_stall_cycles, Some(4000));
        assert_eq!(sample.stack.len(), 32);

        // Without exact_ip, stall cycles are omitted so invalid-RIP samples are not attributed.
        let inexact_record = sample_record(99, &rest);
        let Some(Ok((Record::Sample(inexact), _))) =
            next_with_options(&inexact_record, &[], &[99], FixedPeriods::NONE)
        else {
            panic!("inexact ibs sample");
        };
        assert_eq!(inexact.ibs_stall_cycles, None);
        assert_eq!(inexact.tagged(), None);

        // shorten_stacks keeps RAW intact while trimming STACK_USER from 32 to 8 bytes.
        let mut shortened_bytes = Vec::new();
        let count = shorten_stacks(
            &exact_record,
            &only_samples(&[99], &[99], 8),
            &mut shortened_bytes,
        );
        assert_eq!(count, 1);
        let Some(Ok((Record::Sample(short), short_len))) =
            next_with_options(&shortened_bytes, &[], &[99], FixedPeriods::NONE)
        else {
            panic!("shortened ibs sample");
        };
        assert_eq!(short_len, shortened_bytes.len());
        assert_eq!(short.ibs_stall_cycles, Some(4000));
        assert_eq!(short.stack.len(), 8);
        assert_eq!(short.stack_asked, 8);
    }
}
