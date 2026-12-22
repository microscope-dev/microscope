use microscope_debuginfo::unwind::{FRAME_POINTER, PROGRAM_COUNTER, STACK_POINTER};

use super::*;

const SYSTEM: Range<u64> = 0x7000_0000..0x7000_8000;
const TASK: Range<u64> = 0xc000_0000..0xc000_2000;

/// Where a function that moves to the system stack takes it up.
const LEFT_SYSTEM: u64 = SYSTEM.end - 0x100;

const AT: u64 = 0x40_0010;
const RESUMES: u64 = 0x40_5000;
const SAVED_SP: u64 = 0xc000_1800;
const SAVED_BP: u64 = 0xc000_1900;

/// A thread whose goroutine saved its registers, unless it has none.
struct Thread {
    goroutine: Option<Goroutine>,
    vdso_sp: u64,
    words: Vec<(u64, u64)>,
}

impl Thread {
    fn new() -> Self {
        Self {
            goroutine: Some(Goroutine {
                g: 0xc100,
                stack: TASK,
                sp: SAVED_SP,
                pc: RESUMES,
                bp: SAVED_BP,
                lr: None,
            }),
            vdso_sp: 0,
            words: Vec::new(),
        }
    }

    fn scheduling() -> Self {
        Self {
            goroutine: None,
            ..Self::new()
        }
    }
}

impl GoThread for Thread {
    fn read(&self, address: u64) -> Option<u64> {
        self.words
            .iter()
            .find_map(|&(at, word)| (at == address).then_some(word))
    }

    fn system(&self) -> Result<SystemStack, Reason> {
        Ok(SystemStack {
            stack: SYSTEM,
            sp: LEFT_SYSTEM,
        })
    }

    fn goroutine(&self) -> Result<Option<Goroutine>, Reason> {
        Ok(self.goroutine.clone())
    }

    fn stack_of(&self, g: u64) -> Result<Range<u64>, Reason> {
        self.goroutine
            .as_ref()
            .filter(|goroutine| goroutine.g == g)
            .map(|goroutine| goroutine.stack.clone())
            .ok_or_else(|| "no such goroutine".into())
    }

    fn vdso_sp(&self) -> Result<u64, Reason> {
        Ok(self.vdso_sp)
    }
}

fn frame(sp: u64) -> RegisterFile {
    RegisterFile::new([
        (PROGRAM_COUNTER, AT),
        (STACK_POINTER, sp),
        (FRAME_POINTER, 0xc000_1a00),
    ])
}

/// What a crossing did, and the caller's program counter, stack and frame pointers.
fn crossed(
    function: &str,
    sp: u64,
    after_call: bool,
    thread: &Thread,
) -> (&'static str, Option<[Option<u64>; 3]>) {
    let frame = frame(sp);
    let x86 = Architecture::X86_64;
    let crossing = cross(x86, Some(function), &frame, after_call, thread).expect("a crossing");
    let read = |registers: &RegisterFile| {
        Some([PROGRAM_COUNTER, STACK_POINTER, FRAME_POINTER].map(|number| registers.get(number)))
    };
    match &crossing {
        Crossing::Stay => ("stay", None),
        Crossing::Resume(registers) => ("resume", read(registers)),
        Crossing::Continue(registers) => ("continue", read(registers)),
        Crossing::Begin(registers) => ("begin", read(registers)),
        Crossing::Outermost => ("outermost", None),
    }
}

const ON_TASK: u64 = TASK.start + 0x1000;
const ON_SYSTEM: u64 = SYSTEM.end - 0x40;

const LEAVING: [&str; 4] = [
    "runtime.mcall",
    "runtime.morestack",
    "runtime.morestack_noctxt",
    "runtime.morestack.abi0",
];

#[test]
fn a_function_has_its_caller_beside_it_until_it_switches() {
    let thread = Thread::new();
    for function in LEAVING
        .into_iter()
        .chain(["runtime.systemstack", "runtime.asmcgocall"])
    {
        for after_call in [false, true] {
            assert_eq!(
                crossed(function, ON_TASK, after_call, &thread),
                ("stay", None),
                "{function}"
            );
        }
    }
    assert_eq!(crossed("gogo", ON_SYSTEM, false, &thread), ("stay", None));
}

#[test]
fn a_function_that_left_its_goroutine_continues_where_that_was_called() {
    for function in LEAVING {
        assert_eq!(
            crossed(function, ON_SYSTEM, true, &Thread::new()),
            (
                "continue",
                Some([Some(RESUMES), Some(SAVED_SP), Some(SAVED_BP)])
            ),
            "{function}"
        );
        assert_eq!(
            crossed(function, ON_SYSTEM, true, &Thread::scheduling()),
            ("outermost", None),
            "{function}"
        );
    }
}

#[test]
fn a_function_that_will_return_to_its_goroutine_resumes_in_its_own_frame_there() {
    let there = Some([Some(AT), Some(SAVED_SP), Some(SAVED_BP)]);
    let thread = Thread::new();
    assert_eq!(
        crossed("runtime.systemstack", ON_SYSTEM, true, &thread),
        ("resume", there)
    );
    for own in [0, 16, 24] {
        assert_eq!(
            crossed("runtime.asmcgocall", LEFT_SYSTEM - own, false, &thread),
            ("resume", there)
        );
    }
}

/// The scheduler calls C too, with a goroutine that left its stack earlier.
#[test]
fn a_call_into_c_from_the_system_stack_has_its_caller_there() {
    let sp = LEFT_SYSTEM - 0x200;
    let mut thread = Thread::new();
    let beside = |thread: &Thread| crossed("runtime.asmcgocall", sp, false, thread);
    assert_eq!(beside(&thread), ("stay", None));

    thread.words = vec![(sp + 8, 0), (sp, sp + 24)];
    assert_eq!(
        beside(&thread),
        ("resume", Some([Some(AT), Some(sp + 24), Some(0xc000_1a00)]))
    );

    // Words of someone else's, before it has written its own.
    for (g, kept) in [(0xc100, sp + 24), (0, sp + 0x400), (0, sp)] {
        thread.words = vec![(sp + 8, g), (sp, kept)];
        assert_eq!(beside(&thread), ("stay", None));
    }
}

/// The goroutine's stack can move while C runs, so what is kept is a depth.
#[test]
fn a_call_into_c_resumes_as_deep_in_its_goroutines_stack_as_it_was() {
    let mut thread = Thread::new();
    thread.words = vec![(ON_SYSTEM + 8, 0xc100), (ON_SYSTEM, 0x300)];
    let (what, registers) = crossed("runtime.asmcgocall", ON_SYSTEM, true, &thread);
    assert_eq!(what, "resume");
    assert_eq!(registers.and_then(|[_, sp, _]| sp), Some(TASK.end - 0x300));

    // Deeper than the stack is, and a goroutine the thread does not run.
    for (g, depth) in [(0xc100, 0x9000), (0xdead, 0x300)] {
        thread.words = vec![(ON_SYSTEM + 8, g), (ON_SYSTEM, depth)];
        let frame = frame(ON_SYSTEM);
        let function = Some("runtime.asmcgocall");
        assert!(cross(Architecture::X86_64, function, &frame, true, &thread).is_err());
    }
}

/// It has loaded the goroutine's stack pointer, and has only to jump.
#[test]
fn a_thread_about_to_enter_a_goroutine_is_where_that_will_go_on() {
    for function in ["gogo", "runtime.gogo.abi0"] {
        let (what, registers) = crossed(function, ON_TASK, false, &Thread::new());
        assert_eq!(what, "begin", "{function}");
        assert_eq!(
            registers,
            Some([Some(RESUMES), Some(ON_TASK), Some(0xc000_1a00)])
        );
    }
}

#[test]
fn a_function_with_no_rule_and_a_goroutine_that_saved_nothing_are_errors() {
    let x86 = Architecture::X86_64;
    let frame = frame(ON_SYSTEM);
    for function in [None, Some("runtime.unheard_of")] {
        assert!(cross(x86, function, &frame, true, &Thread::new()).is_err());
    }

    let mut thread = Thread::new();
    if let Some(goroutine) = &mut thread.goroutine {
        goroutine.sp = 0;
    }
    assert!(cross(x86, Some("runtime.mcall"), &frame, true, &thread).is_err());
}

/// It aligns its stack pointer for the vDSO even where it need not leave its stack.
#[test]
fn a_function_calling_the_vdso_has_its_frame_where_it_kept_it() {
    const R12: DwarfRegister = DwarfRegister::new(12);
    let resumed = |vdso_sp, own| {
        let mut frame = frame(ON_SYSTEM);
        frame.set(R12, own);
        let thread = Thread {
            vdso_sp,
            ..Thread::new()
        };
        let function = Some("runtime.nanotime1.abi0");
        match cross(Architecture::X86_64, function, &frame, true, &thread) {
            Ok(Crossing::Stay) => None,
            Ok(Crossing::Resume(registers)) => registers.get(STACK_POINTER),
            other => panic!("{other:?}"),
        }
    };
    for own in [ON_TASK, ON_SYSTEM + 0x18] {
        assert_eq!(resumed(ON_TASK, own), Some(own));
        assert_eq!(resumed(0, own), None, "it is not calling the vDSO");
    }
    assert_eq!(resumed(ON_TASK, 0xdead), None, "it has yet to keep it");
}

#[test]
fn on_arm64_a_function_that_called_save_g_has_its_goroutines_registers() {
    use microscope_debuginfo::unwind::aarch64::{FP, LR, PC, SP};

    const CALLER: u64 = 0x40_9000;

    let crossed = |function: &str, sp: u64, returns_to: u64| {
        let frame = RegisterFile::new([(PC, AT), (SP, sp), (FP, 0xc000_1a00), (LR, returns_to)]);
        let arm = Architecture::Aarch64;
        cross(arm, Some(function), &frame, false, &Thread::new()).expect("a crossing")
    };
    let saved = |registers: &RegisterFile| {
        assert_eq!(
            [PC, SP, FP].map(|number| registers.get(number)),
            [Some(RESUMES), Some(SAVED_SP), Some(SAVED_BP)]
        );
    };

    for function in LEAVING {
        for returns_to in [CALLER, AT + 4, AT - 0x100] {
            let crossing = crossed(function, ON_TASK, returns_to);
            assert!(
                matches!(crossing, Crossing::Stay),
                "{function} to {returns_to:#x}: {crossing:?}"
            );
        }
        for returns_to in [AT, AT - 12] {
            match crossed(function, ON_TASK, returns_to) {
                Crossing::Continue(registers) => saved(&registers),
                other => panic!("{function} from {returns_to:#x}: {other:?}"),
            }
        }
    }

    let crossing = crossed("gogo", ON_SYSTEM, CALLER);
    assert!(matches!(crossing, Crossing::Stay), "gogo: {crossing:?}");
    match crossed("gogo", ON_SYSTEM, AT) {
        Crossing::Begin(registers) => saved(&registers),
        other => panic!("gogo: {other:?}"),
    }
}
