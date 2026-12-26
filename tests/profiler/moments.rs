//! Every sample describes one moment: its frames were all on the stack at once.

use std::process::{Command, Stdio};

use microscope::AssemblySyntax;
use microscope::profiler::{InstructionWeights, Profile, Query, SampledStack, StackEnding};

use crate::support::{self, Scenario, ScratchDir};

/// The rounds of each sibling's loop, whose share of all rounds is its share of the time.
const SIBLINGS: [u64; 8] = [20, 40, 60, 80, 100, 120, 140, 240];

fn recorded(
    launcher: Option<&std::ffi::OsStr>,
    options: &[&str],
    (fixture, arguments): (&str, &[&str]),
) -> Profile {
    let scratch = ScratchDir::new("profile-moments");
    let path = scratch.path().join("moments.usprof");
    let microscope = support::microscope_bin();
    let mut command = match launcher {
        Some(launcher) => {
            let mut command = Command::new(launcher);
            command.arg(microscope);
            command
        }
        None => Command::new(microscope),
    };
    let output = command
        .args(["record", "--syscalls", "off", "--off-cpu", "off"])
        .args(options)
        .arg("-o")
        .arg(&path)
        .arg("--")
        .arg(Scenario::fixture(fixture))
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let profile = Profile::read(&path).expect("read the recording").profile;
    check_reader(&profile, launcher.is_some());
    profile
}

/// The recorder falls back to perf's stacks if BPF does not load.
fn check_reader(profile: &Profile, bpf: bool) {
    let reader = profile.setting("stack reader");
    assert_eq!(reader == Some("BPF"), bpf, "{reader:?}");
}

fn has(stack: &SampledStack, function: &str) -> bool {
    stack.functions.iter().any(|name| name == function)
}

/// None of the siblings calls another, and each has the share of the time it costs.
fn check_siblings(profile: &Profile) {
    let stacks = profile.stacks();
    let in_siblings: Vec<_> = stacks
        .iter()
        .filter(|stack| has(stack, "siblings"))
        .collect();
    assert!(in_siblings.len() > 500, "{} samples", in_siblings.len());

    for stack in &in_siblings {
        let nested = stack
            .functions
            .iter()
            .filter(|name| name.starts_with("sibling_"))
            .count();
        assert!(nested <= 1, "siblings call each other: {stack:?}");
    }

    // The kernel may have lowered its sampling limit so far that a few heavy samples
    // decide the shares.
    if in_siblings.len() < 2000 {
        return;
    }

    let total: u64 = in_siblings.iter().map(|stack| stack.weight).sum();
    let rounds: u64 = SIBLINGS.iter().sum();
    for sibling in SIBLINGS {
        let name = format!("sibling_{sibling}");
        let own: u64 = in_siblings
            .iter()
            .filter(|stack| stack.functions.first() == Some(&name))
            .map(|stack| stack.weight)
            .sum();
        let (share, cost) = (own * 1000 / total, sibling * 1000 / rounds);
        assert!(
            share.abs_diff(cost) < 40,
            "{name} has {share} thousandths of the time and costs {cost}"
        );
    }
}

#[test]
fn functions_called_in_turn_are_never_shown_calling_each_other() {
    let program = ("profile-moments", &["siblings", "2000000"][..]);
    let profile = recorded(None, &["--rate", "4999"], program);
    check_siblings(&profile);
    check_instructions(&profile);
}

/// Without the load, the program takes half the time.
#[test]
fn a_slow_load_owns_the_time_the_processor_waits_for_it() {
    let program = ("profile-slow-load", &["with", "4000000"][..]);
    let profile = recorded(None, &["--rate", "4999"], program);
    let stacks = profile.stacks();
    let weight = |in_load: bool| -> u64 {
        stacks
            .iter()
            .filter(|stack| !in_load || stack.functions.first().is_some_and(|f| f == "slow_load"))
            .map(|stack| stack.weight)
            .sum()
    };
    let share = weight(true) * 100 / weight(false);
    assert!(share >= 35, "slow_load has {share}% of the time");

    if !cfg!(target_arch = "x86_64") {
        return;
    }
    let hottest_in = |profile: &Profile| -> (String, InstructionWeights) {
        let code = profile
            .disassemble_weighted(
                &Query::default(),
                "slow_load",
                AssemblySyntax::default(),
                true,
            )
            .expect("disassemble the function");
        let instructions = code.blocks.iter().flat_map(|block| &block.instructions);
        let hottest = instructions.max_by_key(|instruction| instruction.own);
        (hottest.expect("an instruction").text(), code.weights)
    };
    let precision = profile.setting("precision");
    let (hottest, weights) = hottest_in(&profile);
    match precision {
        // Without PEBS (e.g. a virtualized PMU) or with constant-skid precise_ip=1,
        // hardware cycles interrupts land 1 instruction after the stalling load (`ret`).
        Some("imprecise" | "precise_ip=1") => {
            assert!(
                hottest.contains("mov eax") || hottest == "ret",
                "not the load or its skidded successor ({precision:?}, {weights:?}): {hottest}"
            );
            // Still verify software-timer back-attribution end-to-end on this host.
            let timer = recorded(None, &["--event", "cpu-clock", "--rate", "4999"], program);
            let (timer_hottest, timer_weights) = hottest_in(&timer);
            assert_eq!(timer_weights, InstructionWeights::Previous);
            assert!(
                timer_hottest.contains("mov eax"),
                "not the load under cpu-clock ({:?}): {timer_hottest}",
                timer.setting("precision"),
            );
        }
        _ => {
            assert!(
                hottest.contains("mov eax"),
                "not the load ({precision:?}, {weights:?}): {hottest}"
            );
        }
    }
}

/// A function's instructions share exactly its own time, whichever event names them.
fn check_instructions(profile: &Profile) {
    let events = profile.recorded_events();
    let records = |name: &str| events.iter().any(|event| event.name == name);
    let own: u64 = profile
        .stacks()
        .iter()
        .filter(|stack| {
            stack
                .functions
                .first()
                .is_some_and(|name| name == "sibling_240")
        })
        .map(|stack| stack.weight)
        .sum();

    let measured = records("ibs-stalls");
    for (stalls, expected) in [
        (false, InstructionWeights::Sampled),
        (true, InstructionWeights::Stalls),
    ] {
        let code = profile
            .disassemble_weighted(
                &Query::default(),
                "sibling_240",
                AssemblySyntax::default(),
                stalls,
            )
            .expect("disassemble the function");
        let expected = match profile.setting("precision") {
            Some("software-clock") if cfg!(target_arch = "x86_64") => InstructionWeights::Previous,
            _ if measured => expected,
            _ => InstructionWeights::Sampled,
        };
        assert_eq!(code.weights, expected, "{events:?}");
        let shared: u64 = code
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .map(|instruction| instruction.own)
            .sum();
        assert_eq!(shared, own, "{expected:?}");
    }
}

mod bpf {
    use super::*;

    fn launcher() -> std::ffi::OsString {
        std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher")
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
    fn functions_called_in_turn_are_never_shown_calling_each_other() {
        check_siblings(&recorded(
            Some(&launcher()),
            &["--rate", "4999"],
            ("profile-moments", &["siblings", "2000000"]),
        ));
    }

    /// Most of these samples interrupt the kernel, some as it saves the registers.
    #[test]
    #[cfg(target_arch = "x86_64")]
    #[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
    fn a_system_call_is_shown_on_the_path_that_made_it() {
        for options in [
            &["--rate", "4999"][..],
            &["--rate", "4999", "--kernel-stacks"],
        ] {
            let profile = recorded(
                Some(&launcher()),
                options,
                ("profile-moments", &["paths", "16000000"]),
            );
            let stacks = profile.stacks();
            let (mut alpha, mut beta) = (0, 0);
            for stack in &stacks {
                let (in_alpha, in_beta) = (
                    has(stack, "alpha_call") || has(stack, "alpha_path"),
                    has(stack, "beta_call") || has(stack, "beta_path"),
                );
                assert!(!(in_alpha && in_beta), "two paths at once: {stack:?}");
                if stack.ending != StackEnding::Complete {
                    continue;
                }
                for (path, call) in [("alpha_path", "alpha_call"), ("beta_path", "beta_call")] {
                    let at = |name: &str| stack.functions.iter().position(|f| f == name);
                    if let Some(called) = at(call) {
                        assert_eq!(at(path), Some(called + 1), "{stack:?}");
                    }
                }
                alpha += usize::from(in_alpha);
                beta += usize::from(in_beta);
            }
            assert!(alpha > 100 && beta > 100, "{alpha} and {beta} samples");

            let unfinished = stacks
                .iter()
                .filter(|stack| stack.ending != StackEnding::Complete)
                .count();
            assert!(
                unfinished * 10 < stacks.len(),
                "{unfinished} of {} stacks are unfinished",
                stacks.len()
            );
        }
    }

    /// Past the end of the copied stack, only the kernel's call chain has the callers.
    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
    fn a_stack_deeper_than_its_copy_keeps_its_outermost_callers() {
        let profile = recorded(
            Some(&launcher()),
            &["--rate", "999"],
            ("profile-moments", &["deep", "1000000"]),
        );
        let stacks = profile.stacks();
        let deep: Vec<_> = stacks
            .iter()
            .filter(|stack| has(stack, "siblings"))
            .collect();
        let whole = deep
            .iter()
            .filter(|stack| {
                let depth = stack.functions.iter().filter(|name| *name == "descend");
                depth.count() == 81 && has(stack, "main")
            })
            .count();
        assert!(deep.len() > 200, "{} samples", deep.len());
        assert!(
            whole * 100 >= deep.len() * 99,
            "{whole} of {} stacks reach main: {:?}",
            deep.len(),
            deep.first()
        );
    }
    /// A ring with no room for a sample's stack still takes the top of it, or else
    /// neither: no sample is kept without saying why it ends where it does.
    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
    fn a_recorder_that_stalls_counts_every_stack_it_shortened() {
        use nix::sys::signal::{Signal, kill};
        use std::time::{Duration, Instant};

        let dir = ScratchDir::new("moments-stalled");
        let out = dir.path().join("stalled.usprof");
        let mut recorder = Command::new(launcher())
            .arg(support::microscope_bin())
            .args(["record", "--preset", "dev", "--syscalls", "off"])
            .args(["--off-cpu", "off", "-o"])
            .arg(&out)
            .arg("--")
            .arg(Scenario::fixture("profile-moments"))
            .args(["deep", "2000000"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the recorder");
        let pid = nix::unistd::Pid::from_raw(i32::try_from(recorder.id()).expect("a pid"));

        // At 999 samples a second the ring is full well within one pause. A pause before
        // the program starts would only interrupt the recorder loading BPF.
        let started = || {
            let threads = std::fs::read_dir(format!("/proc/{pid}/task"));
            threads.into_iter().flatten().flatten().any(|thread| {
                let children = std::fs::read_to_string(thread.path().join("children"));
                children
                    .unwrap_or_default()
                    .split_whitespace()
                    .any(|child| {
                        let name = std::fs::read_to_string(format!("/proc/{child}/comm"));
                        name.is_ok_and(|name| name.trim() == "profile-moments")
                    })
            })
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !started() && recorder.try_wait().expect("poll the recorder").is_none() {
            assert!(Instant::now() < deadline, "the program never started");
            std::thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
        }
        let status = loop {
            if let Some(status) = recorder.try_wait().expect("wait for the recorder") {
                break status;
            }
            let _ = kill(pid, Signal::SIGSTOP);
            std::thread::sleep(Duration::from_millis(60)); // sleep-ok: workload
            let _ = kill(pid, Signal::SIGCONT);
            std::thread::sleep(Duration::from_millis(60)); // sleep-ok: workload
        };
        assert!(status.success(), "{status}");

        let profile = Profile::read(&out).expect("read the recording").profile;
        check_reader(&profile, true);
        let ended = |why: &str| -> u64 {
            let stacks = profile.stacks();
            let ended = stacks.iter().filter(
                |stack| matches!(&stack.ending, StackEnding::Truncated(reason) if reason.starts_with(why)),
            );
            ended.count() as u64
        };
        let (shortened, lost) = (profile.shortened_stacks(), profile.lost_samples());
        // One that interrupts the kernel before it saves the registers has no frames at all.
        // One kept without what BPF recorded still has its instruction.
        let stacks = profile.stacks();
        let bare = stacks.iter().find(|stack| {
            !stack.functions.is_empty()
                && matches!(&stack.ending, StackEnding::Truncated(why) if why == "no stack")
        });
        assert!(
            bare.is_none(),
            "{bare:?}, {shortened} shortened, {lost} lost"
        );
        assert!(
            shortened > 0 && lost > 0,
            "{shortened} shortened, {lost} lost"
        );
        assert!(ended("stack copy shortened") <= shortened);
    }
}
