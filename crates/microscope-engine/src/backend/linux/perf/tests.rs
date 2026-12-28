use std::process::{Command, ExitStatus};
use std::thread::JoinHandle;

use super::*;

#[test]
fn a_full_queue_pauses_a_clocks_sampling_but_never_a_breakpoints() {
    const LIMIT: usize = 64;
    let drain = |behind, shorten| Pass::Drain { behind, shorten };

    let breakpoint = |queued| Pass::of(queued, LIMIT, false, false);
    assert_eq!(breakpoint(0), drain(false, false));
    assert_eq!(breakpoint(LIMIT - 1), drain(false, false));
    assert_eq!(breakpoint(LIMIT), Pass::Wait);
    assert_eq!(breakpoint(2 * LIMIT), Pass::Wait);

    let clock = |queued| Pass::of(queued, LIMIT, true, true);
    assert_eq!(clock(47), drain(false, false));
    assert_eq!(clock(48), drain(false, true));
    assert_eq!(clock(LIMIT - 1), drain(false, true));
    assert_eq!(clock(LIMIT), drain(true, true));

    assert_eq!(Pass::of(LIMIT, LIMIT, true, false), drain(true, false));

    let queued = |source| {
        let options = EventOptions {
            source,
            extra_sources: Vec::new(),
            stack_bytes: 512,
            bpf_stacks: false,
            kernel: false,
            ring_pages: 1,
            switches: false,
        };
        collection_buffer(&options).is_some()
    };
    let period = Duration::from_millis(1);
    assert!(queued(Source::Clock { period }));
    assert!(queued(Source::Breakpoint {
        address: 0x1000,
        period: 1
    }));
    assert!(!queued(Source::Mappings));
}

#[test]
fn sampling_is_on_while_nothing_holds_it_off() {
    use Hold::{Behind, Ended, Snapshot};

    let mut gate = Gate::default();
    let mut on = true;
    let mut seen = Vec::new();
    for (time, who, held) in [
        (30, Snapshot, true),
        (60, Snapshot, false),
        (70, Behind, true),
        (80, Snapshot, true),
        (90, Behind, false),
        (100, Snapshot, false),
        (110, Snapshot, true),
        (120, Behind, true),
        (130, Snapshot, false),
        (140, Behind, false),
        (150, Behind, true),
        (160, Ended, true),
        (170, Behind, false),
    ] {
        if let Some(now) = gate.hold(who, held, time) {
            assert_ne!(now, on, "{who:?} at {time} toggled to the same state");
            on = now;
        }
        seen.push((time, on));
    }

    assert_eq!(
        seen,
        [
            (30, false),
            (60, true),
            (70, false),
            (80, false),
            (90, false),
            (100, true),
            (110, false),
            (120, false),
            (130, false),
            (140, true),
            (150, false),
            (160, false),
            (170, false),
        ]
    );
    assert!(gate.paused);

    let mut gate = Gate::default();
    gate.hold(Ended, true, 10);
    gate.hold(Behind, true, 20);
    assert!(!gate.paused, "only read late");
}

fn mapping_end() -> u64 {
    let maps = std::fs::read_to_string("/proc/self/maps").expect("read maps");
    let ranges: Vec<(u64, u64, bool)> = maps
        .lines()
        .filter_map(|line| {
            let (range, rest) = line.split_once(' ')?;
            let (start, end) = range.split_once('-')?;
            Some((
                u64::from_str_radix(start, 16).ok()?,
                u64::from_str_radix(end, 16).ok()?,
                rest.starts_with('r'),
            ))
        })
        .collect();
    ranges
        .windows(2)
        .find(|pair| pair[0].2 && pair[1].0 > pair[0].1 + 0x1000)
        .map(|pair| pair[0].1)
        .expect("a readable mapping with a gap after it")
}

#[test]
fn the_mapping_at_an_address_is_its_line_of_the_map() {
    let pid = std::process::id();
    let all = mappings(pid).expect("read maps");
    assert!(all.len() > 1);

    for mapped in all.iter().filter(|mapped| mapped.path != b"[vsyscall]") {
        for address in [mapped.start, mapped.end - 1] {
            assert_eq!(
                mapping_at(pid, address).expect("query").as_ref(),
                Some(mapped)
            );
        }
    }

    let stack = 0_u64;
    assert_eq!(
        mapping_at(pid, (&raw const stack).addr() as u64).expect("query"),
        None
    );

    let listed: Vec<Mapped> = all
        .into_iter()
        .filter(|mapped| mapped.path != b"[vsyscall]")
        .collect();
    let mut addresses = vec![(&raw const stack).addr() as u64];
    addresses.extend(
        listed
            .iter()
            .flat_map(|mapped| [mapped.end - 1, mapped.start]),
    );
    assert_eq!(mappings_at(pid, &addresses).expect("query"), listed);
}

#[test]
fn open_errors_name_their_cause_once() {
    let cause = || std::io::Error::from_raw_os_error(libc::EINVAL);
    for error in [
        OpenError::Denied {
            paranoid: "2".into(),
            error: cause(),
        },
        OpenError::Event {
            cpu: 0,
            error: cause(),
        },
        OpenError::Ring(cause()),
        OpenError::Cpus(cause()),
        OpenError::NoProcess(cause()),
    ] {
        let shown = format!("{:#}", anyhow::Error::from(error));
        assert_eq!(shown.matches("Invalid argument").count(), 1, "{shown}");
    }

    let denied = OpenError::Denied {
        paranoid: "4".into(),
        error: std::io::Error::from_raw_os_error(libc::EACCES),
    }
    .to_string();
    assert!(
        denied.contains(&super::super::syscalls::bpf::setcap_command()),
        "{denied}"
    );
    assert!(denied.contains("cap_sys_ptrace"), "{denied}");
}

#[test]
fn a_full_ring_counts_the_samples_it_lost_apart_from_other_records() {
    const PERIOD_NS: u64 = 1_000_000;
    let options = EventOptions {
        source: Source::Clock {
            period: Duration::from_nanos(PERIOD_NS),
        },
        extra_sources: Vec::new(),
        stack_bytes: 512,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 1,
        switches: true,
    };
    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/profile-switches");
    let launched = launch(
        Command::new(program),
        &options,
        &LaunchOptions::default(),
        |_, _| Ok(()),
    )
    .expect("launch the program");
    launched.gate.open().expect("open the gate");
    let status = launched
        .exit
        .join()
        .expect("the launch thread ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");

    let counts = launched.events.counts();
    let possible = counts.counted / PERIOD_NS + launched.events.cpus.len() as u64;
    assert!(
        (1..=possible).contains(&counts.lost_samples),
        "lost {counts:?}, but {possible} samples were possible"
    );
    assert!(
        counts.lost_records > 10 * possible,
        "lost {counts:?}, though the ring was never read"
    );
}

#[test]
fn a_reader_that_falls_behind_shortens_stacks_instead_of_pausing_sampling() {
    let (events, exit, gate, spinning) = spin_with_deep_copies();
    let status = events
        .read_while(|| {
            gate.open().expect("open the gate");
            until("stacks are shortened", || events.counts().shortened > 0);
            drop(spinning);
            exit.join()
        })
        .expect("the launch thread ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");

    let counts = events.counts();
    assert_eq!(events.behind(Some(sys::monotonic())), []);
    assert!(counts.shortened > 0, "{counts:?}");

    let mut blocks = Blocks::default();
    events.drain_blocks(&mut blocks);
    assert!(blocks.filled.len() > 1, "{} blocks", blocks.filled.len());
    let (mut long, mut short) = (0, 0);
    for block in &blocks.filled {
        let crate::target::sample_event::SampleBlock::PerfBytes(bytes) = block else {
            continue;
        };
        let mut rest = bytes.as_slice();
        while let Some(Ok((record, length))) = decode::next(rest) {
            rest = &rest[length..];
            if let decode::Record::Sample(sample) = record {
                if sample.stack_asked > u64::from(SHORT_STACK_BYTES) {
                    long += 1;
                } else {
                    assert_eq!(sample.stack_asked, u64::from(SHORT_STACK_BYTES));
                    assert!(
                        sample.user_chain().next().is_some(),
                        "a sample lost its chain"
                    );
                    short += 1;
                }
            }
        }
        assert!(rest.is_empty(), "a record spans blocks");
    }
    assert_eq!(short, counts.shortened);
    assert!(
        long > 0 && long * 65528 < QUEUE_BYTES as u64,
        "{long} long samples"
    );
}

#[test]
fn a_reader_far_behind_pauses_sampling_instead_of_losing_samples() {
    let (mut events, exit, gate, spinning) = spin_with_deep_copies();
    events.queue_bytes = 4 * 1024 * 1024;
    let (status, exited) = events.read_while(|| {
        gate.open().expect("open the gate");
        until("sampling pauses", || events.is_behind());
        drop(spinning);
        (exit.join(), sys::monotonic())
    });
    let status = status
        .expect("the launch thread ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");

    let end = sys::monotonic();
    assert_eq!(events.behind(None), []);
    let spans = events.behind(Some(end));
    assert!(
        matches!(spans[..], [(start, until)] if start < exited && until == end),
        "{spans:?}, though the program exited at {exited} and the test ended at {end}"
    );
    assert_eq!(events.behind(Some(end)), []);
}

/// Runs three busy processes to their end.
fn run_busily(source: Source, extra_sources: Vec<Source>) -> Events {
    let options = EventOptions {
        source,
        extra_sources,
        stack_bytes: 512,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 1,
        switches: false,
    };
    let count = "i=0; while [ $i -lt 50000 ]; do i=$((i + 1)); done";
    let mut command = Command::new("sh");
    command.args(["-c", &format!("({count}) & ({count}) & {count}; wait")]);
    let Launched {
        events, exit, gate, ..
    } = launch(command, &options, &LaunchOptions::default(), |_, _| Ok(()))
        .expect("launch the program");
    gate.open().expect("open the gate");
    let status = exit
        .join()
        .expect("the launch thread ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");
    events
}

#[test]
fn an_event_that_always_has_a_counter_runs_as_long_as_the_program() {
    let clock = Source::Clock {
        period: Duration::from_millis(20),
    };
    let events = run_busily(clock, Vec::new());

    let counts = events.counts();
    let [ran] = counts.events_ran[..] else {
        panic!("one event: {counts:?}");
    };
    assert!(counts.program_ran > 10_000_000, "{counts:?}");
    assert!(
        ran.abs_diff(counts.program_ran) < counts.program_ran / 50,
        "{counts:?}"
    );

    events.hold(Hold::Snapshot, true);
    assert_eq!(events.counts().program_ran, 0, "sampling was paused");
}

#[test]
fn the_main_sampler_keeps_its_counter_when_other_events_take_turns() {
    // More than any CPU has counters for.
    const OTHERS: usize = 16;

    if let Err(error) = sys::open_counter(
        0,
        sys::TYPE_HARDWARE,
        sys::COUNT_HW_BRANCH_MISSES,
        false,
        true,
    ) {
        eprintln!("skipped: no hardware counters: {error}");
        return;
    }

    let branch_misses = Source::Event {
        event: crate::target::perf_types::SampleEventKind::BranchMisses,
        period: 1 << 40,
        freq: false,
    };
    let counts = run_busily(branch_misses, vec![branch_misses; OTHERS]).counts();
    let (main, others) = counts.events_ran.split_first().expect("the main sampler");
    let whole = counts.program_ran / 50 * 49;
    assert!(
        others.iter().all(|&ran| ran < whole),
        "the others take turns: {counts:?}"
    );
    assert!(*main >= whole, "{counts:?}");
}

#[test]
fn a_waiting_processor_wakes_when_the_reader_queues_samples() {
    let (events, exit, gate, spinning) = spin_with_deep_copies();
    let never = sys::handoff().expect("an eventfd");
    let (waited, queued, status) = events.read_while(|| {
        gate.open().expect("open the gate");
        let began = std::time::Instant::now();
        events.wait(Duration::from_secs(20), never.as_fd());
        let (waited, queued) = (began.elapsed(), events.queued());
        drop(spinning);
        (waited, queued, exit.join())
    });
    let status = status
        .expect("the launch thread ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");
    assert!(queued > 0, "woke after {waited:?} with nothing queued");
    assert!(waited < Duration::from_secs(5), "waited {waited:?}");
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "{what} within 20 s");
        std::thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
    }
}

fn spin_with_deep_copies() -> (
    Events,
    JoinHandle<std::io::Result<ExitStatus>>,
    LaunchGate,
    std::io::PipeWriter,
) {
    let options = EventOptions {
        source: Source::Clock {
            period: Duration::from_millis(1),
        },
        extra_sources: Vec::new(),
        stack_bytes: 65528,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 128,
        switches: false,
    };
    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/profile-switches");
    let (stop, spinning) = std::io::pipe().expect("a pipe");
    let mut command = Command::new(program);
    command.args(["0", "-1", "8"]).stdin(stop);
    let Launched {
        events, exit, gate, ..
    } = launch(command, &options, &LaunchOptions::default(), |_, _| Ok(()))
        .expect("launch the program");
    (events, exit, gate, spinning)
}

#[test]
fn the_reader_does_not_spin_on_the_rings_of_an_exited_program() {
    let options = EventOptions {
        source: Source::Clock {
            period: Duration::from_millis(20),
        },
        extra_sources: Vec::new(),
        stack_bytes: 512,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 16,
        switches: false,
    };
    let Launched {
        events, exit, gate, ..
    } = launch(
        Command::new("true"),
        &options,
        &LaunchOptions::default(),
        |_, _| Ok(()),
    )
    .expect("launch the program");

    events.read_while(|| {
        gate.open().expect("open the gate");
        let status = exit.join().expect("the launch thread ends").expect("wait");
        assert!(status.success(), "{status}");
        std::thread::sleep(Duration::from_millis(500)); // sleep-ok: workload
    });
    let cpu = events.reader_cpu();
    assert!(cpu < Duration::from_millis(20), "the reader took {cpu:?}");
}

#[test]
fn a_program_paused_from_sampling_still_records_the_processes_it_starts() {
    let options = EventOptions {
        source: Source::Clock {
            period: Duration::from_millis(1),
        },
        extra_sources: Vec::new(),
        stack_bytes: 512,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 16,
        switches: false,
    };
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let (mut said, saying) = std::io::pipe().expect("pipe");
    let mut command = Command::new("sh");
    command
        .args(["-c", "echo ready; read line; (:); :"])
        .stdin(reader)
        .stdout(saying);
    let Launched {
        events, exit, gate, ..
    } = launch(command, &options, &LaunchOptions::default(), |_, _| Ok(()))
        .expect("launch the program");

    let status = events.read_while(|| {
        gate.open().expect("open the gate");
        let mut ready = [0_u8; 6];
        std::io::Read::read_exact(&mut said, &mut ready).expect("the shell starts");
        events.hold(Hold::Snapshot, true);
        let paused = sys::monotonic();
        std::io::Write::write_all(&mut writer, b"\n").expect("release the shell");
        (exit.join(), paused)
    });
    let (status, paused) = status;
    let status = status
        .expect("the launch thread ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");

    let mut records = Vec::new();
    events.drain(&mut records);
    let mut forks = 0;
    let mut rest = records.as_slice();
    while let Some(Ok((record, length))) = decode::next(rest) {
        rest = &rest[length..];
        if record.time().is_none_or(|time| time < paused) {
            continue;
        }
        assert!(!matches!(record, decode::Record::Sample(_)), "{record:?}");
        forks += usize::from(matches!(record, decode::Record::Fork { .. }));
    }
    assert_eq!(forks, 1);
}

#[test]
fn each_read_is_filled_whole_or_not_at_all_and_the_rest_read_on() {
    let pid = std::process::id();
    let end = mapping_end();
    let source: Vec<[u8; 8]> = (0..1500u64).map(u64::to_le_bytes).collect();
    let at = |index: usize| crate::VirtualAddress::new(source[index].as_ptr() as u64);

    let mut plan: Vec<(crate::VirtualAddress, usize, bool)> = (0..source.len())
        .map(|index| (at(index), 8, true))
        .collect();
    plan[1] = (crate::VirtualAddress::new(end - 8), 16, false);
    plan[3] = (crate::VirtualAddress::new(end + 8), 8, false);
    plan[4] = (crate::VirtualAddress::new(end - 8), 16, false);
    plan[1023] = (crate::VirtualAddress::new(end + 8), 8, false);
    plan[1024] = (crate::VirtualAddress::new(end - 8), 16, false);

    let mut buffers: Vec<Vec<u8>> = plan.iter().map(|&(_, len, _)| vec![0xee; len]).collect();
    let mut reads: Vec<(crate::VirtualAddress, &mut [u8])> = plan
        .iter()
        .zip(buffers.iter_mut())
        .map(|(&(address, _, _), buffer)| (address, buffer.as_mut_slice()))
        .collect();
    let filled = read_memory_each(pid, &mut reads);
    drop(reads);

    let expected: Vec<bool> = plan.iter().map(|&(_, _, whole)| whole).collect();
    assert_eq!(filled, expected);
    for (index, buffer) in buffers.iter().enumerate() {
        if expected[index] {
            assert_eq!(buffer.as_slice(), &source[index], "read {index}");
        }
    }
}

#[test]
fn a_process_that_is_gone_fills_no_read() {
    let mut child = std::process::Command::new("true").spawn().expect("spawn");
    let pid = child.id();
    child.wait().expect("wait");
    let mut bytes = [0; 8];
    let mut reads = [(crate::VirtualAddress::new(0x40_0000), &mut bytes[..])];
    assert_eq!(read_memory_each(pid, &mut reads), [false]);
}

#[test]
fn affinity_cpus_limits_rings_to_allowed_cpus() {
    let online = online_cpus().expect("online CPUs");
    let target_cpu = online[0];
    let handle = std::thread::spawn(move || {
        let mut set = nix::sched::CpuSet::new();
        set.set(target_cpu as usize).expect("set CPU");
        nix::sched::sched_setaffinity(nix::unistd::Pid::from_raw(0), &set)
            .expect("pin thread to one CPU");

        assert_eq!(affinity_cpus(0).expect("affinity"), vec![target_cpu]);

        let options = EventOptions {
            source: Source::Clock {
                period: Duration::from_millis(1),
            },
            extra_sources: Vec::new(),
            stack_bytes: 512,
            bpf_stacks: false,
            kernel: false,
            ring_pages: 1024,
            switches: false,
        };
        let launched = launch(
            Command::new("true"),
            &options,
            &LaunchOptions::default(),
            |_, _| Ok(()),
        )
        .expect("launch pinned target");
        assert_eq!(launched.events.ring_count(), 1);
        assert!(launched.events.pages() >= min_pages(options.stack_bytes));
        launched.gate.open().expect("open gate");
        let status = launched.exit.join().expect("join").expect("wait");
        assert!(status.success(), "{status}");
    });
    handle.join().expect("pinned thread");
}

#[test]
fn the_dev_presets_stack_copy_leaves_room_for_a_second_recording() {
    use crate::profiler::{DEEP_STACK_COPY, DEV_STACK_COPY};

    assert_eq!(min_pages(DEV_STACK_COPY), min_pages(DEEP_STACK_COPY));
}

#[test]
fn a_target_pinned_with_cpu_gets_full_rings_only_on_its_cpus() {
    let online = online_cpus().expect("online CPUs");
    let options = EventOptions {
        source: Source::Clock {
            period: Duration::from_millis(1),
        },
        extra_sources: Vec::new(),
        stack_bytes: 512,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 128,
        switches: false,
    };
    let launch_options = LaunchOptions {
        cpus: Some(CpuList::parse(&online[0].to_string()).expect("a CPU list")),
        ..LaunchOptions::default()
    };
    let launched = launch(Command::new("true"), &options, &launch_options, |_, _| {
        Ok(())
    })
    .expect("launch pinned target");

    // The rest keep a ring for a target that widens its own affinity.
    let fewest = min_pages(options.stack_bytes) * sys::page_size();
    let sizes: Vec<usize> = launched.events.rings.iter().map(sys::Ring::size).collect();
    assert_eq!(sizes.len(), online.len());
    assert!(sizes[0] >= fewest, "{sizes:?}");
    assert!(sizes[1..].iter().all(|&size| size == fewest), "{sizes:?}");
    assert_eq!(launched.events.pages() * sys::page_size(), sizes[0]);

    launched.gate.open().expect("open gate");
    let status = launched.exit.join().expect("join").expect("wait");
    assert!(status.success(), "{status}");
}

#[test]
fn cpu_list_parses_formats_and_rejects_invalid_ranges() {
    let list = CpuList::parse(" 3, 0-2, 2 , 5-6 ").expect("parse cpu list");
    assert_eq!(list.as_slice(), &[0, 1, 2, 3, 5, 6]);
    assert_eq!(list.to_string(), "0-3,5-6");
    assert_eq!(CpuList::parse(&list.to_string()).expect("roundtrip"), list);

    for bad in [
        "",
        " ",
        "0,",
        ",1",
        "0,,2",
        "3-1",
        "1-2-3",
        "-1",
        "0-4294967295",
        "abc",
    ] {
        assert!(CpuList::parse(bad).is_err(), "expected error for '{bad}'");
    }
}

#[test]
fn topdown_l2_splits_backend_bound_into_memory_and_core_for_amd_and_intel() {
    let (mem, core) = compute_amd_backend_l2(64.0, Some(750), Some(1000));
    assert!((mem.unwrap() - 48.0).abs() < 1e-9);
    assert!((core.unwrap() - 16.0).abs() < 1e-9);

    // Ratio > 1.0 clamps cleanly rather than yielding negative core bound.
    let (mem_clamped, core_clamped) = compute_amd_backend_l2(50.0, Some(1200), Some(1000));
    assert!((mem_clamped.unwrap() - 50.0).abs() < 1e-9);
    assert!((core_clamped.unwrap() - 0.0).abs() < 1e-9);

    // Missing or zero denominator yields None gracefully.
    assert_eq!(
        compute_amd_backend_l2(50.0, Some(10), Some(0)),
        (None, None)
    );
    assert_eq!(compute_amd_backend_l2(50.0, None, Some(100)), (None, None));

    let (imem, icore) = compute_intel_backend_l2(60.0, Some(450), 1000);
    assert!((imem.unwrap() - 45.0).abs() < 1e-9);
    assert!((icore.unwrap() - 15.0).abs() < 1e-9);

    // Intel mem_bound slightly exceeding backend_bound clamps cleanly.
    let (imem_c, icore_c) = compute_intel_backend_l2(40.0, Some(500), 1000);
    assert!((imem_c.unwrap() - 40.0).abs() < 1e-9);
    assert!((icore_c.unwrap() - 0.0).abs() < 1e-9);

    assert_eq!(compute_intel_backend_l2(60.0, None, 1000), (None, None));
    assert_eq!(compute_intel_backend_l2(60.0, Some(10), 0), (None, None));
}

#[test]
fn read_maps_bytes_falls_back_to_task_maps_when_leader_is_empty() {
    let root = std::env::temp_dir().join(format!("microscope-perf-maps-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let task_dir = root.join("task").join("1001");
    std::fs::create_dir_all(&task_dir).expect("create task dir");
    std::fs::write(root.join("maps"), b"").expect("write empty leader maps");
    let fallback = b"1000-2000 r-xp 00000000 00:01 7 /opt/bin/app\n";
    std::fs::write(task_dir.join("maps"), fallback).expect("write task maps");

    let bytes = read_maps_bytes_in(&root).expect("read fallback maps");
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(bytes, fallback);
}

#[test]
fn user_only_sampling_excludes_the_kernel_on_every_event_including_sideband() {
    for source in [
        Source::Clock {
            period: Duration::from_millis(1),
        },
        Source::Event {
            event: crate::target::perf_types::SampleEventKind::Cycles,
            period: 1000,
            freq: true,
        },
        Source::Breakpoint {
            address: 0x1000,
            period: 1,
        },
        Source::Mappings,
    ] {
        for kernel in [false, true] {
            let options = EventOptions {
                source,
                extra_sources: Vec::new(),
                stack_bytes: 512,
                bpf_stacks: false,
                kernel,
                ring_pages: 4,
                switches: true,
            };
            let primary = attr(&options, 0, true);
            assert_eq!(
                primary.flags & sys::flag::EXCLUDE_KERNEL != 0,
                !kernel,
                "primary attr for {source:?} with kernel={kernel}"
            );
            if let Some(sideband) = sideband_attr(&options, 0, true) {
                assert_eq!(
                    sideband.flags & sys::flag::EXCLUDE_KERNEL != 0,
                    !kernel,
                    "sideband attr for {source:?} with kernel={kernel}"
                );
            }
        }
    }
}

#[test]
fn an_event_opens_at_the_kernels_limit_if_asked_for_a_higher_frequency() {
    let attr = |flags| sys::Attr {
        size: sys::ATTR_SIZE,
        kind: sys::TYPE_SOFTWARE,
        config: sys::COUNT_SW_CPU_CLOCK,
        sample_period: 1 << 40,
        flags: sys::flag::DISABLED | sys::flag::EXCLUDE_KERNEL | flags,
        ..sys::Attr::default()
    };
    sys::open(&attr(sys::flag::FREQ), 0, -1).expect("a lower frequency");

    let mut invalid = attr(sys::flag::FREQ);
    invalid.sample_type = 1 << 63;
    let error = sys::open(&invalid, 0, -1).expect_err("an unknown sample type");
    assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
}

#[test]
fn killer_sends_sigterm_for_graceful_shutdown_and_falls_back_to_sigkill() {
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::process::ExitStatusExt as _;

    let options = EventOptions {
        source: Source::Clock {
            period: Duration::from_millis(5),
        },
        extra_sources: Vec::new(),
        stack_bytes: 512,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 4,
        switches: false,
    };

    // 1. Child with SIGTERM handler finishes gracefully without waiting the full timeout.
    let marker = std::env::temp_dir().join(format!(
        "microscope-sigterm-graceful-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&marker);
    let (ready_r, ready_w) = std::io::pipe().expect("pipe");
    let mut graceful_cmd = Command::new("sh");
    graceful_cmd
        .args([
            "-c",
            "trap 'printf ok > \"$1\"; kill $child 2>/dev/null; exit 0' TERM; sleep 30 & child=$!; echo ready; wait $child", // sleep-ok: parked
            "_",
            marker.to_str().expect("utf8 path"),
        ])
        .stdout(ready_w);
    let launched = launch(graceful_cmd, &options, &LaunchOptions::default(), |_, _| {
        Ok(())
    })
    .expect("launch graceful child");
    launched.gate.open().expect("open gate");
    let mut ready_line = String::new();
    BufReader::new(ready_r)
        .read_line(&mut ready_line)
        .expect("read ready");
    assert_eq!(ready_line.trim(), "ready");

    let started = std::time::Instant::now();
    launched.killer.kill();
    let status = launched.exit.join().expect("join").expect("wait");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "graceful shutdown should return promptly: {:?}",
        started.elapsed()
    );
    assert!(status.success(), "expected clean exit 0, got {status}");
    let contents = std::fs::read_to_string(&marker).expect("graceful marker written");
    let _ = std::fs::remove_file(&marker);
    assert_eq!(contents, "ok");

    // 2. Child ignoring SIGTERM is terminated by SIGKILL once the grace window elapses.
    let (stubborn_rx, stubborn_tx) = std::io::pipe().expect("pipe");
    let mut stubborn_cmd = Command::new("sh");
    stubborn_cmd
        .args(["-c", "trap '' TERM; echo ready; exec sleep 30"]) // sleep-ok: parked
        .stdout(stubborn_tx);
    let launched2 = launch(stubborn_cmd, &options, &LaunchOptions::default(), |_, _| {
        Ok(())
    })
    .expect("launch stubborn child");
    launched2.gate.open().expect("open gate");
    let mut ready_line2 = String::new();
    BufReader::new(stubborn_rx)
        .read_line(&mut ready_line2)
        .expect("read ready 2");
    assert_eq!(ready_line2.trim(), "ready");

    launched2
        .killer
        .kill_with_timeout(Duration::from_millis(100));
    let status2 = launched2.exit.join().expect("join").expect("wait");
    assert_eq!(
        status2.signal(),
        Some(libc::SIGKILL),
        "stubborn child must fall back to SIGKILL, got {status2}"
    );
}
