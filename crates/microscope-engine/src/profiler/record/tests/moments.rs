use zerocopy::IntoBytes as _;

use super::*;
use crate::process_atlas::sampler_wire::{RECORD_MOMENT, RawMomentRecord, RawRecord};

/// AMD IBS names the instruction it tagged, beside registers from when it moment
/// the thread: at worst in the kernel, on the first instructions of a system call.
#[test]
fn a_precise_samples_stack_is_of_where_it_interrupted_and_not_of_its_instruction() {
    const EXACT_IP: u16 = 1 << 14;
    const CX: usize = 2;
    const IP: usize = 8;
    const FLAGS: usize = 9;
    const R11: usize = 13;

    let descend = {
        use object::{Object as _, ObjectSymbol as _};
        let data = std::fs::read(test_program("profile-stacks-gcc-o2-nofp")).unwrap();
        let file = object::File::parse(data.as_slice()).unwrap();
        let symbol = file
            .symbols()
            .find(|symbol| symbol.name() == Ok("descend"))
            .expect("descend");
        symbol.address() + symbol.size() / 2
    };

    let recorded = recorded_stacks();
    let stacks = |records: &[u8]| {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.copies_stacks_of(16 * 1024);
        processor.set_tagged_stream(0, 1);
        processor.ingest(records, None);
        let mut streams = [Vec::new(), Vec::new()];
        let capture = processor.finish();
        for (sample, &stack) in capture.samples.stack.iter().enumerate() {
            let event = capture.sample_events.get(sample).copied().unwrap_or(0);
            let frames = capture.stack_frames(stack);
            let names = frames.map(|frame| {
                let function = capture.frame_lines(frame).function.last().copied();
                function.map_or("", |id| capture.string(capture.functions.name[id as usize]))
            });
            streams[event as usize].push(names.map(str::to_owned).collect::<Vec<_>>());
        }
        streams
    };
    let tagged = |entered: bool| {
        let mut records = recorded.clone();
        let (mut at, mut precise) = (0, None);
        while let Some(Ok((record, length))) = decode::next(&recorded[at..]) {
            if let decode::Record::Mmap(mapped) = record
                && mapped.path.ends_with(b"profile-stacks-gcc-o2-nofp")
            {
                // The linker gives this fixture's code its file offsets as addresses.
                precise = Some(mapped.start - mapped.file_offset + descend);
            } else if let decode::Record::Sample(sample) = record
                && let Some(precise) = precise
                && sample.stack_asked > 0
            {
                let registers = sample.registers.iter().collect::<Vec<_>>();
                let stack = sample.stack.as_ptr().addr() - recorded.as_ptr().addr();
                let first = stack - 8 - 8 * registers.len();
                let mut set = |at: usize, value: u64| {
                    records[at..at + 8].copy_from_slice(&value.to_le_bytes());
                };

                set(at + 16, precise);
                set(first + 8 * IP, precise);
                if entered {
                    set(first + 8 * CX, registers[IP]);
                    set(first + 8 * R11, registers[FLAGS]);
                    set(first + 8 * FLAGS, registers[FLAGS] & !(1 << 9));
                    let chain = sample.user_chain().count();
                    for link in 0..chain {
                        set(first - 8 - 8 * (link + 1), precise);
                    }
                }
                let misc = u16::from_le_bytes([records[at + 4], records[at + 5]]) | EXACT_IP;
                records[at + 4..at + 6].copy_from_slice(&misc.to_le_bytes());
            }
            at += length;
        }
        records
    };

    let [plain, none] = stacks(&recorded);
    assert!(
        plain.len() > 50 && none.is_empty(),
        "{} samples",
        plain.len()
    );
    for entered in [false, true] {
        let [moment, instructions] = stacks(&tagged(entered));
        assert_eq!(moment, plain, "entered: {entered}");
        assert!(instructions.len() > 50, "{} tagged", instructions.len());
        for stack in instructions {
            assert_eq!(
                stack.first().map(String::as_str),
                Some("descend"),
                "{stack:?}"
            );
            assert_eq!(stack.len(), 2, "no callers: {stack:?}");
        }
    }
}

/// A thread's registers in DWARF order, as BPF reads them from the kernel.
const USER_REGISTERS: [u64; 17] = {
    let mut registers = [0; 17];
    registers[7] = 0x7000_0000;
    registers[16] = 0x0040_1000;
    registers
};

fn moment_record(
    time: u64,
    (syscall, abi): (u64, u32),
    registers: Option<[u64; 17]>,
    stack: &[u8],
) -> Vec<u8> {
    let size = size_of::<RawMomentRecord>() + stack.len();
    let record = RawMomentRecord {
        header: RawRecord {
            kind: RECORD_MOMENT,
            size: u32::try_from(size).expect("small"),
            tid: 8,
            tgid: 7,
        },
        syscall,
        abi,
        known: u32::from(registers.is_some()),
        regs: registers.unwrap_or_default(),
        asked: 4096,
        copied: u32::try_from(stack.len()).expect("small"),
    };
    // perf pads what follows the size to a multiple of eight bytes with it.
    let mut rest = u32::try_from(size + 4)
        .expect("small")
        .to_le_bytes()
        .to_vec();
    rest.extend_from_slice(record.as_bytes());
    rest.extend_from_slice(stack);
    rest.extend_from_slice(&[0; 4]);
    perf_record(42, time, &rest)
}

#[test]
fn kernel_samples_keep_the_user_stack_and_a_sample_time_syscall_leaf() {
    for (enabled, kernel, metadata, expected) in [
        (true, true, Some((0, 0)), Some("[kernel: read]")),
        (true, true, Some((1, 0)), Some("[kernel: write]")),
        (true, true, Some((u64::MAX, 0)), Some("[kernel: unknown]")),
        (true, true, Some((0, 3)), Some("[kernel: unknown]")),
        (true, true, None, Some("[kernel: unknown]")),
        (true, false, Some((0, 0)), None),
        (false, true, Some((0, 0)), None),
        (false, true, None, None),
    ] {
        check_kernel_sample(enabled, kernel, metadata, expected);
    }
}

fn check_kernel_sample(
    enabled: bool,
    kernel: bool,
    metadata: Option<(u64, u32)>,
    expected: Option<&str>,
) {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.set_kernel_stacks(enabled);
    processor.interpret(vec![42]);
    let mut output = Vec::new();
    if let Some((syscall, abi)) = metadata {
        let regs = USER_REGISTERS;
        output.extend(moment_record(10_500, (syscall, abi), Some(regs), &[]));
    }

    let mut rest = Vec::new();
    for word in [
        1000_u64,
        2,
        (-128_i64).cast_unsigned(),
        0xffff_ffff_8100_0000,
        2,
    ] {
        rest.extend_from_slice(&word.to_le_bytes());
    }
    let mut registers = [0_u64; 18];
    registers[7] = 0x7000_0000;
    registers[8] = 0x0040_1000;
    for word in registers.into_iter().chain([0]) {
        rest.extend_from_slice(&word.to_le_bytes());
    }
    let mut sample = with_instruction(perf_record(1, 10_000, &rest), 0x0040_1000);
    sample[4..6].copy_from_slice(&(if kernel { 1_u16 } else { 2 }).to_le_bytes());
    output.extend(sample);
    processor.ingest(&output, Some(9_000));
    processor.ingest(&[], None);
    let capture = processor.finish();
    let frames: Vec<_> = capture.stack_frames(capture.samples.stack[0]).collect();
    if let Some(expected) = expected {
        let leaf = capture.frame_lines(frames[0]);
        assert_eq!(
            capture.frames.kind[frames[0] as usize],
            FrameKind::Kernel as u8
        );
        assert_eq!(
            capture.string(capture.functions.name[leaf.function[0] as usize]),
            expected
        );
    } else {
        assert!(
            frames
                .iter()
                .all(|frame| capture.frames.kind[*frame as usize] != FrameKind::Kernel as u8)
        );
    }
    assert!(frames.iter().any(|frame| {
        let frame = capture.frames.row(*frame as usize);
        frame.kind == FrameKind::Native as u8 && frame.address == 0x0040_1000
    }));
    assert!(
        !frames
            .iter()
            .any(|frame| capture.frames.address[*frame as usize] == 0xffff_ffff_8100_0000)
    );
}

/// A sample of the kernel, whose own registers, chain and stack are all different
/// from what BPF recorded.
fn sample_record_of_the_kernel(time: u64) -> Vec<u8> {
    let mut rest = Vec::new();
    for word in [1000_u64, 2, (-512_i64).cast_unsigned(), 0x0040_1000, 2] {
        rest.extend_from_slice(&word.to_le_bytes());
    }
    for word in std::iter::repeat_n(0xbad_u64, 18).chain([0]) {
        rest.extend_from_slice(&word.to_le_bytes());
    }
    let mut sample = with_instruction(perf_record(1, time, &rest), 0x0040_1000);
    sample[4..6].copy_from_slice(&1_u16.to_le_bytes());
    sample
}

fn moment_of(
    registers: Option<[u64; 17]>,
    copied: &[u8],
) -> (Vec<(crate::unwind::DwarfRegister, u64)>, Vec<u64>, Vec<u8>) {
    let record = sample_record_of_the_kernel(10_000);
    let Some(Ok((decode::Record::Sample(sample), _))) = decode::next_of(&record, &[]) else {
        panic!("a sample");
    };
    let moment = crate::process_atlas::sampler_wire::Moment {
        syscall: None,
        registers,
        stack: copied,
        asked: 4096,
    };
    let (mut read, mut chain) = (vec![(crate::unwind::PROGRAM_COUNTER, 7)], vec![7]);
    let at = perf::RegistersAt::Interrupt;
    let stack = moment::read(&sample, Some(&moment), at, (&mut read, &mut chain));
    let bytes = stack.bytes.to_vec();
    (read, chain, bytes)
}

#[test]
fn every_register_bpf_recorded_keeps_its_own_number() {
    let mut registers: [u64; 17] = std::array::from_fn(|number| 100 + number as u64);
    registers[16] = 0x0040_1000;
    let (read, chain, stack) = moment_of(Some(registers), &[3; 16]);
    assert_eq!(read.len(), 17);
    for (number, value) in (0..).zip(registers) {
        let number = crate::unwind::DwarfRegister::new(number);
        assert!(read.contains(&(number, value)), "{number:?} is {value:#x}");
    }
    assert_eq!((chain, stack), (vec![0x0040_1000], vec![3; 16]));
}

#[test]
fn a_chain_from_another_moment_than_the_registers_is_dropped() {
    let (_, chain, _) = moment_of(Some([5; 17]), &[]);
    assert!(chain.is_empty(), "{chain:x?}");
}

#[test]
fn registers_the_kernel_had_yet_to_save_are_unknown_and_so_is_the_chain() {
    let (read, chain, _) = moment_of(None, &[]);
    assert_eq!((read, chain), (vec![], vec![]));
}

/// A lost sample leaves its record behind, and a virtual machine can be paused between
/// a record and its sample, whichever of the two the kernel times first.
#[test]
fn a_sample_takes_the_last_record_before_it_however_far_apart_their_times() {
    const READ: (u64, u32) = (0, 0);
    const WRITE: (u64, u32) = (1, 0);

    for sampled in [30_000_000, 30_050_000, 35_300_000, 19_000_000] {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.set_kernel_stacks(true);
        processor.interpret(vec![42]);
        let mut records = moment_record(10_000_000, READ, Some(USER_REGISTERS), &[]);
        records.extend(moment_record(30_000_000, WRITE, Some(USER_REGISTERS), &[]));
        records.extend(sample_record_of_the_kernel(sampled));
        processor.ingest(&records, None);

        let capture = processor.finish();
        let frames: Vec<_> = capture.stack_frames(capture.samples.stack[0]).collect();
        let leaf = capture.frame_lines(frames[0]).function[0];
        let name = capture.string(capture.functions.name[leaf as usize]);
        assert_eq!(name, "[kernel: write]", "sampled at {sampled}");
    }
}
