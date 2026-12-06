//! Checks the interpreter against what a real CPU did for each case in
//! `scripts/cpu-oracle.c`, as `scripts/cpu-oracle.sh` recorded it in
//! `oracle.txt`. The test reads only that file, so it runs the same anywhere.

use std::collections::BTreeSet;

use iced_x86::{Code, Decoder, DecoderOptions, Instruction, RflagsBits};

use super::ops::IMPLEMENTED;
use super::{
    ADJUST, CARRY, DIRECTION, Fault, OVERFLOW, Outcome, PARITY, Registers, SIGN, STATUS_FLAGS,
    ZERO, execute,
};
use crate::sim::memory::{AddressSpace, Backing, Protection};

const ORACLE: &str = include_str!("oracle.txt");

const CASES: &str = include_str!("../../../../../scripts/cpu-oracle.c");

const CODE: u64 = 0x1000_0000;

const DATA: u64 = 0x2000_0000;

const PAGE: u64 = 0x1000;

const AT: u64 = CODE + 0x800;

const NAMES: [&str; 16] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];

fn number(text: &str) -> u64 {
    u64::from_str_radix(text.trim_start_matches("0x"), 16)
        .unwrap_or_else(|_| panic!("{text} is not a hex number"))
}

fn pairs(text: &str) -> impl Iterator<Item = (&str, u64)> {
    text.split_whitespace().map(|pair| {
        let (name, value) = pair.split_once('=').expect("name=value");
        (name, number(value))
    })
}

fn register(name: &str) -> Option<usize> {
    NAMES.iter().position(|&candidate| candidate == name)
}

/// Sets a register, the flags, fs, or a data word named `m<address>`.
fn set(registers: &mut Registers, data: &mut [u8], name: &str, value: u64) {
    if let Some(index) = register(name) {
        registers.general[index] = value;
    } else if name == "flags" {
        registers.rflags = value;
    } else if name == "fs" {
        registers.fs_base = value;
    } else if let Some(address) = name.strip_prefix('m') {
        let at = usize::try_from(number(address) - DATA).expect("in the data page");
        data[at..at + 8].copy_from_slice(&value.to_le_bytes());
    } else {
        panic!("unknown name {name}");
    }
}

/// The data page's bytes before a case, as `scripts/cpu-oracle.c` fills it.
fn pattern() -> Vec<u8> {
    (0..PAGE)
        .map(|offset| u8::try_from((offset * 29 + 7) & 0xff).expect("a byte"))
        .collect()
}

fn undefined_flags(instruction: &Instruction) -> u64 {
    let iced = instruction.rflags_undefined();
    [
        (RflagsBits::CF, CARRY),
        (RflagsBits::PF, PARITY),
        (RflagsBits::AF, ADJUST),
        (RflagsBits::ZF, ZERO),
        (RflagsBits::SF, SIGN),
        (RflagsBits::OF, OVERFLOW),
    ]
    .into_iter()
    .filter(|&(bit, _)| iced & bit != 0)
    .fold(0, |flags, (_, flag)| flags | flag)
}

/// The registers, memory, and data page a case starts with: a code page of
/// int3 with the instruction at `AT`, and the data page.
fn start(base: &Registers, bytes: &[u8], inputs: &str) -> (Registers, AddressSpace, Vec<u8>) {
    let mut code = vec![0xcc; usize::try_from(PAGE).expect("a page fits usize")];
    let offset = usize::try_from(AT - CODE).expect("an offset");
    code[offset..offset + bytes.len()].copy_from_slice(bytes);

    let mut registers = Registers { rip: AT, ..*base };
    let mut data = pattern();
    for (name, value) in pairs(inputs) {
        set(&mut registers, &mut data, name, value);
    }

    let mut memory = AddressSpace::default();
    memory.map(
        CODE,
        CODE + PAGE,
        Protection::READ_EXECUTE,
        Backing::Anonymous,
    );
    memory.map(
        DATA,
        DATA + PAGE,
        Protection::READ_WRITE,
        Backing::Anonymous,
    );
    assert!(memory.poke_bytes(CODE, &code) && memory.poke_bytes(DATA, &data));
    (registers, memory, data)
}

/// Runs one recorded case through the interpreter. Returns the instruction's
/// form if it ran without a fault, or how the interpreter differed.
fn check(base: &Registers, line: &str) -> Result<Option<Code>, String> {
    let [text, bytes, inputs, result] = line
        .split(" | ")
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "a malformed line".to_owned())?;
    let bytes = bytes
        .split_whitespace()
        .map(|byte| u8::from_str_radix(byte, 16).expect("a hex byte"))
        .collect::<Vec<_>>();

    let (mut registers, mut memory, data) = start(base, &bytes, inputs);

    let mut decoder = Decoder::with_ip(64, &bytes, AT, DecoderOptions::NONE);
    let instruction = decoder.decode();
    if instruction.len() != bytes.len() {
        return Err(format!("{text} does not decode as one instruction"));
    }

    // The interpreter runs one iteration of a rep string instruction per step
    // and leaves rip on it, as a single-stepped CPU does.
    let before = registers;
    let mut outcome = execute(&mut registers, &mut memory, false).outcome;
    for _ in 0..PAGE {
        if !(instruction.has_rep_prefix() && outcome == Outcome::Completed && registers.rip == AT) {
            break;
        }
        outcome = execute(&mut registers, &mut memory, false).outcome;
    }
    let page = memory
        .peek_bytes(DATA, data.len())
        .expect("the data page is mapped");

    let (kind, rest) = result.split_once(' ').unwrap_or((result, ""));
    if let Some(fault) = kind.strip_prefix("fault=") {
        let [signal, code, address] = fault
            .split('/')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| "a malformed fault".to_owned())?;
        let expected = Outcome::Fault(Fault {
            signal: signal.parse().expect("a signal"),
            code: code.parse().expect("a code"),
            address: Some(number(address)),
        });
        if outcome != expected {
            return Err(format!(
                "the interpreter reported {outcome:?}, not {expected:?}"
            ));
        }
        if registers != before || page != data {
            return Err("the fault changed registers or memory".to_owned());
        }
        return Ok(None);
    }

    let expected_outcome = match kind {
        "completed" => Outcome::Completed,
        "breakpoint" => Outcome::Breakpoint,
        "syscall" => Outcome::Syscall,
        other => return Err(format!("an unknown result {other}")),
    };
    if outcome != expected_outcome {
        return Err(format!("the interpreter reported {outcome:?}"));
    }

    let mut expected = before;
    let mut expected_data = data;
    for (name, value) in pairs(rest) {
        if name == "rip" {
            expected.rip = value;
        } else {
            set(&mut expected, &mut expected_data, name, value);
        }
    }

    for (index, name) in NAMES.iter().enumerate() {
        let (actual, wanted) = (registers.general[index], expected.general[index]);
        if actual != wanted {
            return Err(format!("{name} is {actual:#x}, the CPU had {wanted:#x}"));
        }
    }
    if registers.rip != expected.rip {
        return Err(format!(
            "rip is {:#x}, the CPU had {:#x}",
            registers.rip, expected.rip
        ));
    }

    // The CPU's value for a flag the manual leaves undefined is not a contract.
    let defined = (STATUS_FLAGS | DIRECTION) & !undefined_flags(&instruction);
    if registers.rflags & defined != expected.rflags & defined {
        return Err(format!(
            "rflags is {:#x}, the CPU had {:#x}, comparing {defined:#x}",
            registers.rflags, expected.rflags
        ));
    }

    for at in (0..page.len()).step_by(8) {
        if page[at..at + 8] != expected_data[at..at + 8] {
            return Err(format!(
                "memory at {:#x} is {:02x?}, the CPU stored {:02x?}",
                DATA + at as u64,
                &page[at..at + 8],
                &expected_data[at..at + 8]
            ));
        }
    }

    Ok(Some(instruction.code()))
}

#[test]
fn the_interpreter_does_what_the_cpu_did_for_every_recorded_case() {
    let mut lines = ORACLE.lines().filter(|line| !line.starts_with('#'));
    let mut base = Registers::default();
    let header = lines.next().expect("a base line");
    for (name, value) in pairs(header.strip_prefix("base ").expect("the base registers")) {
        base.general[register(name).expect("a register")] = value;
    }

    let mut executed = BTreeSet::new();
    let mut differences = Vec::new();
    let mut checked = 0;
    for line in lines {
        checked += 1;
        match check(&base, line) {
            Ok(code) => executed.extend(code),
            Err(difference) => differences.push(format!("{line}\n    {difference}")),
        }
    }

    assert!(checked > 0, "the oracle has no cases");
    assert!(
        differences.is_empty(),
        "{} of {checked} cases differ from the CPU:\n{}",
        differences.len(),
        differences.join("\n")
    );

    let unchecked = IMPLEMENTED
        .iter()
        .filter(|code| !executed.contains(code))
        .collect::<Vec<_>>();
    assert!(
        unchecked.is_empty(),
        "no recorded case runs these implemented forms: {unchecked:?}"
    );
}

#[test]
fn the_oracle_was_recorded_from_the_current_cases() {
    let listed = CASES
        .lines()
        .filter_map(|line| line.strip_prefix("CASE(\"")?.split_once('"'))
        .map(|(text, _)| text)
        .collect::<BTreeSet<_>>();
    let recorded = ORACLE
        .lines()
        .filter_map(|line| line.split_once(" | "))
        .map(|(text, _)| text)
        .collect::<BTreeSet<_>>();

    assert!(!listed.is_empty());
    assert_eq!(
        listed, recorded,
        "src/sim/cpu/oracle.txt is stale; rerun scripts/cpu-oracle.sh"
    );
}
