use zerocopy::IntoBytes as _;

use super::abi::{
    CALL_EXIT_SKIPPED, CALL_PROCESS_EXITED, CALL_STACK_LOST, CONFIG_COUNT, CONFIG_STACK_COPY,
    CONFIG_STACKS, CONFIG_STREAM, COPIED_STACK_NS, COUNTED_NS, RECORD_CALL, RECORD_PY_STACK,
    RECORD_SIGNAL, RECORD_STACK, SIGNAL_INFO_LOST, STACK_NS, STREAMED_NS, per_call,
};
use super::loaded::{OBJECT, PID_LIMIT, Targets, desired_ring_bytes};
use super::probe::{CAP_BPF, CAP_PERFMON, attachment, version};
use super::*;
use crate::capture::records::Truncation;
use crate::syscalls::captures::{self, MOST_BYTES};
use crate::syscalls::stats::BUCKETS;
use crate::syscalls::{Abi, CaptureState, EventFlags, Outcome, SyscallId};

#[test]
fn syscalls_bpf_object_obeys_static_safety_invariants() {
    crate::backend::linux::bpf::assert_object_safe("syscalls.bpf.o", OBJECT);
}

#[test]
fn targets_reject_invalid_pids_without_panicking() {
    assert!(!Targets::valid_pid(0));
    assert!(Targets::valid_pid(1));
    assert!(Targets::valid_pid(PID_LIMIT - 1));
    assert!(!Targets::valid_pid(PID_LIMIT));
    assert!(!Targets::valid_pid(u32::MAX));
}

#[test]
fn count_only_rings_size_to_smallest_unless_streaming() {
    let count_only = BpfOptions {
        count_only: true,
        stack_copy: true,
        ..BpfOptions::default()
    };
    assert_eq!(desired_ring_bytes(count_only), SMALLEST_RING);

    let streamed = BpfOptions {
        count_only: false,
        stack_copy: true,
        ..BpfOptions::default()
    };
    assert_eq!(desired_ring_bytes(streamed), STACK_COPY_RING);
}

#[test]
fn a_traced_process_that_exits_wakes_the_reader_to_check_its_end() {
    let mut running = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("start sleep");
    let mut done = std::process::Command::new("true")
        .spawn()
        .expect("start true");
    let (running_pid, done_pid) = (Pid::new(running.id()), Pid::new(done.id()));
    let mut live = BTreeMap::from([
        (running_pid, exits(running.id())),
        (done_pid, exits(done.id())),
    ]);
    assert!(live.values().all(Option::is_some));

    let began = std::time::Instant::now();
    wait(&[] as &[OwnedFd], &mut live, 10_000).expect("poll");
    let waited = began.elapsed();

    assert!(waited < std::time::Duration::from_secs(5), "{waited:?}");
    assert!(live[&done_pid].is_none() && ended(done.id()));
    assert!(live[&running_pid].is_some() && !ended(running.id()));
    let _ = running.kill();
    let _ = running.wait();
    let _ = done.wait();
}

#[test]
fn short_lists_attach_to_their_functions_and_the_rest_say_why_not() {
    let has = |name: &str| !name.contains("getppid");
    let named = |abi, name| SyscallId::named(abi, name).expect(name);
    let open = [
        named(Abi::X86_64, "openat"),
        named(Abi::X32, "openat"),
        named(Abi::X86_32, "openat"),
    ];
    let chosen = attachment(false, &open, || true, &has);
    assert_eq!(
        chosen.functions,
        ["__x64_sys_openat", "__ia32_compat_sys_openat"]
    );
    assert_eq!(chosen.name(), "fentry");

    let without = [named(Abi::X86_64, "getppid")];
    let fallen = attachment(false, &without, || true, &has);
    assert_eq!(
        (fallen.name(), fallen.reason.as_str()),
        (
            "tp_btf",
            "getppid has no kernel function that BTF describes"
        )
    );
    let all = attachment(true, &[], || unreachable!("every call needs no x32"), &has);
    assert_eq!(all.reason, "every call is traced");

    let many: Vec<SyscallId> = (0..=40)
        .map(|number| SyscallId::new(Abi::X86_64, number))
        .filter(|call| call.name().is_some())
        .collect();
    let wide = attachment(false, &many, || true, &|_: &str| true);
    assert_eq!(wide.name(), "tp_btf", "{wide:?}");

    let no_x32 = |name: &str| !name.starts_with("__x64_compat_");
    let sigaction = [
        named(Abi::X86_64, "rt_sigaction"),
        named(Abi::X32, "rt_sigaction"),
    ];
    let chosen = attachment(false, &sigaction, || false, &no_x32);
    assert_eq!(chosen.functions, ["__x64_sys_rt_sigaction"]);
    let fallen = attachment(false, &sigaction, || true, &no_x32);
    assert_eq!(fallen.name(), "tp_btf");
}

#[test]
fn records_h_and_the_decoders_agree_field_for_field() {
    crate::backend::linux::bpf::assert_mirrors!(
        OBJECT,
        (
            RawArgCopy,
            "arg_copy",
            [kind, when, writes, count, count_arg, pad, size, limit]
        ),
        (
            RawCallSpec,
            "call_spec",
            [
                selected, moves, makes, makes_arg, forks, execs, stat, ends, waits, pad, args
            ]
        ),
        (
            RawFileRecord,
            "file_record",
            [header, fd, mode, ino, magic, rdev, len, cloexec, pad]
        ),
        (
            RawConfig,
            "config",
            [
                slow_ns,
                wake_mark,
                flags,
                elements,
                sample,
                rows,
                cap,
                examples,
                session,
                active,
                single_tgid,
                pad
            ]
        ),
        (
            RawEntry,
            "entry",
            [
                entered, args, nr, tgid, exec_tid, abi, flags, stacked, known, capped, launching,
                pad, session
            ]
        ),
        (RawRecord, "record", [kind, size, tid, tgid]),
        (RawInFlightRecord, "in_flight_record", [tid, pad, entry]),
        (
            RawCallRecord,
            "call_record",
            [header, entered, exited, ret, args, nr, abi, flags, captures]
        ),
        (
            RawCaptureHeader,
            "capture_header",
            [arg, when, state, pad, len, wanted, pad2]
        ),
        (
            RawSpawnRecord,
            "spawn_record",
            [header, time, child, child_tgid]
        ),
        (RawExecRecord, "exec_record", [header, time, pad, len]),
        (
            RawHandoffRecord,
            "handoff_record",
            [header, entered, former, pad]
        ),
        (RawExitRecord, "exit_record", [header, time, code, last]),
        (
            RawSignalRecord,
            "signal_record",
            [header, time, signal, flags, info]
        ),
        (
            RawStatValue,
            "stat_value",
            [
                calls, errors, timed, total_ns, min_ns, max_ns, bytes, log2_ns
            ]
        ),
        (RawStatKey, "stat_key", [tid, tgid, row, reserved]),
        (RawErrnoKey, "errno_key", [tid, tgid, slot, err]),
        (RawDirtyHalf, "dirty_half", [words]),
        (
            RawStackRecord,
            "stack_record",
            [header, frames, copied, entered, interpreted, pad, regs]
        ),
    );
}

fn call_bytes(kind: u32, flags: u8, captures: &[(u8, u8, &[u8])]) -> Vec<u8> {
    let mut tail = Vec::new();
    for &(arg, state, data) in captures {
        let header = RawCaptureHeader {
            arg,
            when: 1,
            state,
            len: u32::try_from(data.len()).expect("small"),
            wanted: if state == 1 { u32::MAX } else { 0 },
            ..RawCaptureHeader::default()
        };

        tail.extend_from_slice(header.as_bytes());
        tail.extend_from_slice(data);
        tail.resize(tail.len().next_multiple_of(8), 0);
    }

    let record = RawCallRecord {
        header: RawRecord {
            kind,
            size: u32::try_from(size_of::<RawCallRecord>() + tail.len()).expect("small"),
            tid: 11,
            tgid: 10,
        },
        entered: 100,
        exited: 250,
        ret: -2,
        args: [1, 2, 3, 4, 5, 6],
        nr: 257,
        abi: 0,
        flags,
        captures: u16::try_from(captures.len()).expect("small"),
    };

    let mut bytes = record.as_bytes().to_vec();
    bytes.extend_from_slice(&tail);
    bytes
}

#[test]
fn unreadable_signal_info_stays_unknown() {
    let raw = RawSignalRecord {
        header: RawRecord {
            kind: RECORD_SIGNAL,
            size: u32::try_from(size_of::<RawSignalRecord>()).expect("small"),
            tid: 11,
            tgid: 10,
        },
        time: 250,
        signal: 10,
        flags: SIGNAL_INFO_LOST | u32::from(CALL_STACK_LOST),
        info: [0; 48],
    };
    assert_eq!(
        decode(raw.as_bytes()),
        Ok(Record::Event(TraceEvent::Signal {
            thread: Tid::new(11),
            process: Pid::new(10),
            time: 250,
            signal: 10,
            code: None,
            sender: None,
            info: None,
            stack: Some(lost_stack()),
        }))
    );
}

#[test]
fn a_record_of_python_frames_decodes_whole() {
    let header = RawRecord {
        kind: RECORD_PY_STACK,
        size: 24,
        tid: 7,
        tgid: 5,
    };
    let mut bytes = header.as_bytes().to_vec();
    bytes.extend([1; 8]);
    bytes.extend([2; 4]);
    assert_eq!(
        decode(&bytes),
        Ok(Record::Python {
            thread: Tid::new(7),
            record: bytes[..24].to_vec(),
        })
    );
    assert_eq!(decode(&bytes[..20]), Err(DecodeError::Short(20)));
}

#[test]
fn a_stack_taken_as_its_call_began_is_merged_by_that_time() {
    for (entered, interpreted, time) in [(0, 1, None), (5_000, 0, Some(5_000))] {
        let raw = RawStackRecord {
            header: RawRecord {
                kind: RECORD_STACK,
                size: u32::try_from(size_of::<RawStackRecord>() + 8).expect("small"),
                tid: 11,
                tgid: 10,
            },
            frames: 1,
            copied: 0,
            entered,
            interpreted,
            pad: 0,
            regs: [0; 17],
        };
        let mut bytes = raw.as_bytes().to_vec();
        bytes.extend(0x40_1000_u64.to_le_bytes());
        let record = decode(&bytes).expect("a stack");
        let merged = record.time();
        let Record::Stack(stack) = record else {
            panic!("a stack: {record:?}");
        };
        assert_eq!(
            (stack.chain, stack.interpreted, merged),
            (vec![0x40_1000], interpreted == 1, time)
        );
    }
}

#[test]
fn call_records_decode_with_their_captures_and_reject_overruns() {
    let bytes = call_bytes(RECORD_CALL, 0, &[(1, 0, b"/etc/hosts"), (2, 1, b"abc")]);
    let Ok(Record::Call(call)) = decode(&bytes) else {
        panic!("a call");
    };

    assert_eq!(
        (call.thread, call.process, call.call.name(), call.outcome),
        (
            Tid::new(11),
            Pid::new(10),
            Some("openat"),
            Outcome::Failed(crate::syscalls::Errno(2))
        )
    );
    assert_eq!(call.duration(), Some(150));
    assert_eq!(&*call.captured[0].bytes, b"/etc/hosts");
    assert_eq!(
        call.captured[1].state,
        CaptureState::Truncated { wanted: u32::MAX }
    );

    let mut bytes = call_bytes(RECORD_CALL, 2 | CALL_PROCESS_EXITED, &[]);
    bytes[std::mem::offset_of!(RawCallRecord, nr)..][..4].copy_from_slice(&231_u32.to_ne_bytes());
    let Ok(Record::Call(call)) = decode(&bytes) else {
        panic!("a call");
    };

    assert_eq!(
        (call.outcome, call.entered, call.exited),
        (Outcome::ProcessExited, None, None)
    );
    assert!(call.flags.contains(EventFlags::ENTRY_UNSEEN));

    for flags in [CALL_PROCESS_EXITED, CALL_EXIT_SKIPPED] {
        let Ok(Record::Call(call)) = decode(&call_bytes(RECORD_CALL, flags, &[])) else {
            panic!("a call");
        };
        assert_eq!(
            (
                call.outcome,
                call.entered.is_some(),
                call.exited,
                call.flags
            ),
            (Outcome::Unavailable, true, None, EventFlags::default()),
            "{flags}"
        );
    }

    let Ok(Record::Call(call)) = decode(&call_bytes(RECORD_CALL, CALL_STACK_LOST, &[])) else {
        panic!("a call");
    };
    let stack = call.stack.expect("a stack that says it was lost");
    assert_eq!(
        (stack.addresses.len(), stack.truncation()),
        (0, Some(Truncation::NoStack))
    );

    let mut bytes = call_bytes(RECORD_CALL, 0, &[(1, 0, b"/etc/hosts")]);
    let header = size_of::<RawCallRecord>();
    bytes[header + 4] = 200;
    assert_eq!(decode(&bytes), Err(DecodeError::Capture(1)));
    assert!(decode(&bytes[..10]).is_err());

    let mut bytes = call_bytes(RECORD_CALL, 0, &[]);
    bytes[std::mem::offset_of!(RawCallRecord, nr)..][..4]
        .copy_from_slice(&0xbfff_ffff_u32.to_ne_bytes());
    assert_eq!(decode(&bytes), Err(DecodeError::Number(0xbfff_ffff)));
}

#[test]
fn copy_rules_reach_the_kernel_as_the_ptrace_engine_follows_them() {
    let options = TraceOptions {
        calls: crate::syscalls::CallSet::none(),
        limits: captures::Limits::default(),
        verbose: false,
        follow: true,
        stacks: None,
        kept_per_second: None,
    };

    let execve = SyscallId::named(Abi::X86_64, "execve").expect("execve");
    let spec = call_spec(execve, &options);

    assert_eq!(
        spec.args[..3]
            .iter()
            .map(|arg| (arg.kind, arg.when))
            .collect::<Vec<_>>(),
        [(1, 0), (3, 0), (4, 0)]
    );
    let read = SyscallId::named(Abi::X86_64, "read").expect("read");
    let spec = call_spec(read, &options);
    assert_eq!(spec.moves, 1);
    assert_eq!(
        (spec.args[1].kind, spec.args[1].when, spec.args[1].count),
        (5, 1, 2)
    );
    assert!(spec.args.iter().all(|arg| arg.limit as usize <= MOST_BYTES));
}

#[test]
fn statistics_fold_over_cpus_and_process_rows_with_their_errnos() {
    let openat = SyscallId::named(Abi::X86_64, "openat").expect("openat");
    let mut one = RawStatValue {
        calls: 3,
        errors: 1,
        timed: 3,
        total_ns: 300,
        min_ns: 50,
        max_ns: 200,
        bytes: 0,
        log2_ns: [0; BUCKETS],
    };

    one.log2_ns[7] = 3;
    let mut two = one;
    two.min_ns = 20;
    let errno = |tgid, tid| RawErrnoKey {
        tid,
        tgid,
        slot: openat.number,
        err: 2,
    };
    let folded = fold(
        Pid::new(7),
        [
            (0, 0, openat, one),
            (0, 0, openat, two),
            (8, 0, openat, one),
            (9, 10, openat, one),
        ],
        [(errno(0, 0), 2), (errno(8, 0), 1), (errno(9, 10), 1)],
    );

    let spilled = &folded.by_call[&(Pid::new(7), Tid::new(0), openat)];
    assert_eq!(
        (
            spilled.calls,
            spilled.min_ns,
            spilled.max_ns,
            spilled.log2_ns[7]
        ),
        (6, 20, 200, 6)
    );
    assert_eq!(spilled.errors_by_errno[&2], 2);

    let child_proc = &folded.by_call[&(Pid::new(8), Tid::new(0), openat)];
    assert_eq!((child_proc.calls, child_proc.errors_by_errno[&2]), (3, 1));

    let thread = &folded.by_call[&(Pid::new(9), Tid::new(10), openat)];
    assert_eq!((thread.calls, thread.errors_by_errno[&2]), (3, 1));
}

#[test]
fn a_call_costs_what_the_programs_still_do_with_it() {
    let copied = CONFIG_STREAM | CONFIG_STACKS | CONFIG_STACK_COPY;
    let walked = CONFIG_STREAM | CONFIG_STACKS;
    let shed = |bits: &[Shed]| Shed(bits.iter().fold(0, |all, bit| all | bit.0));
    assert_eq!(per_call(copied, Shed::default()), COPIED_STACK_NS);
    assert_eq!(per_call(walked, Shed::default()), STACK_NS);
    assert_eq!(per_call(copied, Shed::STACKS), STREAMED_NS);
    assert_eq!(per_call(CONFIG_STREAM, Shed::default()), STREAMED_NS);
    assert_eq!(
        per_call(copied, shed(&[Shed::STACKS, Shed::SAMPLED])),
        COUNTED_NS + STREAMED_NS / 16
    );
    assert_eq!(
        per_call(copied, shed(&[Shed::STACKS, Shed::SAMPLED, Shed::STREAM])),
        COUNTED_NS
    );
    assert_eq!(
        per_call(CONFIG_COUNT | CONFIG_STACKS, Shed::default()),
        COUNTED_NS
    );

    let mut shedding = Shed::default();
    let mut cost = per_call(copied, shedding);
    for rung in [Shed::STACKS, Shed::STRINGS, Shed::SAMPLED, Shed::STREAM] {
        shedding.0 |= rung.0;
        let next = per_call(copied, shedding);
        assert!(next <= cost, "{shedding:?}");
        cost = next;
    }
}

#[test]
fn the_probe_names_what_is_missing() {
    let probe = Probe {
        release: "6.8.0".into(),
        version: Some((6, 8)),
        btf: true,
        capabilities: 0,
        lockdown: None,
        token: None,
        user_namespace: false,
    };

    let message = probe.check().expect_err("unprivileged").to_string();
    assert!(message.contains("has neither"), "{message}");
    assert!(message.contains("--allow-stopping"), "{message}");
    assert!(message.contains(&setcap_command()), "{message}");
    assert!(!message.contains("microscope-bpf"), "{message}");

    let offered = Probe {
        token: Some("/sys/fs/bpf".into()),
        ..probe.clone()
    };

    let message = offered.check().expect_err("unprivileged").to_string();
    assert!(
        message.contains("/sys/fs/bpf offers a BPF token, which microscope cannot use"),
        "{message}"
    );
    let able = Probe {
        capabilities: (1 << CAP_BPF) | (1 << CAP_PERFMON),
        ..probe
    };

    assert!(able.check().is_ok());
    let contained = Probe {
        user_namespace: true,
        ..able.clone()
    };
    assert_eq!(contained.missing(), Some(Missing::UserNamespace));
    let old = Probe {
        version: version("5.10.0-23-amd64"),
        ..able
    };

    assert!(old.check().expect_err("old").to_string().contains("5.15"));
    assert_eq!(version("7.2.5-200.fc44.x86_64"), Some((7, 2)));
}

#[test]
fn setcap_command_formats_and_quotes_binary_paths() {
    use std::path::Path;
    assert_eq!(
        probe::setcap_command_for(Some(Path::new("/usr/local/bin/microscope"))),
        "sudo setcap cap_bpf,cap_perfmon+ep /usr/local/bin/microscope"
    );
    assert_eq!(
        probe::setcap_command_for(Some(Path::new("/tmp/my tools/microscope"))),
        "sudo setcap cap_bpf,cap_perfmon+ep '/tmp/my tools/microscope'"
    );
    assert_eq!(
        probe::setcap_command_for(Some(Path::new("/tmp/a'b/microscope"))),
        "sudo setcap cap_bpf,cap_perfmon+ep '/tmp/a'\\''b/microscope'"
    );
    assert_eq!(
        probe::setcap_command_for(None),
        "sudo setcap cap_bpf,cap_perfmon+ep microscope"
    );
}

#[test]
fn migrated_unreturned_call_pairs_with_entry_from_higher_cpu_ring() {
    use super::abi::RECORD_ENTRY;
    let call = decode(&call_bytes(RECORD_CALL, CALL_EXIT_SKIPPED, &[])).expect("call");
    let (tid, pid, entered) = match &call {
        Record::Call(call) => (call.thread, call.process, call.entered),
        other => panic!("expected call, got {other:?}"),
    };
    let python = Record::Python {
        thread: tid,
        record: vec![1, 2, 3],
    };
    let stack = Record::Stack(SampledStack {
        thread: tid,
        process: pid,
        entered,
        interpreted: true,
        registers: [(crate::unwind::DwarfRegister::new(0), 0); 17],
        chain: Vec::new(),
        copy: Vec::new(),
    });
    let entry = decode(&call_bytes(RECORD_ENTRY, 0, &[(1, 0, b"/etc/hosts")])).expect("entry");
    let mut batch = vec![call, python, stack, entry];
    order_equal_timestamp_entries(&mut batch);
    assert!(matches!(&batch[0], Record::Python { .. }));
    assert!(matches!(&batch[1], Record::Stack(_)));
    assert!(matches!(&batch[2], Record::Entry(_)));
    assert!(matches!(&batch[3], Record::Call(_)));
}

#[test]
fn capped_cpu_ring_clamps_merge_cut_so_migrated_call_never_overtakes_entry_stack() {
    let tid = Tid::new(77);
    let pid = Pid::new(77);
    let call_at = |entered: u64, exited: u64| {
        Record::Call(SyscallEvent {
            thread: tid,
            process: pid,
            call: crate::syscalls::SyscallId::new(crate::syscalls::Abi::X86_64, 0),
            args: [0; 6],
            captured: Vec::new(),
            outcome: crate::syscalls::Outcome::Returned(1),
            entered: Some(entered),
            exited: Some(exited),
            stack: None,
            flags: crate::syscalls::EventFlags::default(),
        })
    };
    let mut ring0: std::collections::VecDeque<Result<Record, &'static str>> =
        (1..=10).map(|t| Ok(call_at(t * 10, t * 10 + 1))).collect();
    ring0.push_back(Ok(Record::Stack(SampledStack {
        thread: tid,
        process: pid,
        entered: Some(200),
        interpreted: false,
        registers: [(crate::unwind::DwarfRegister::new(0), 0); 17],
        chain: Vec::new(),
        copy: Vec::new(),
    })));
    let mut ring1: std::collections::VecDeque<Result<Record, &'static str>> =
        std::collections::VecDeque::from([Ok(call_at(200, 205))]);

    let mut merge = Merge::new(2);
    let mut released = Vec::new();

    // First chunk caps ring 0 at 4 items (`t <= 41`), while ring 1 already holds `t = 205`.
    let b0 = pull_ring_chunk(&mut merge, 0, 4, || ring0.pop_front(), |_| {});
    let b1 = pull_ring_chunk(&mut merge, 1, 4, || ring1.pop_front(), |_| {});
    assert_eq!(b0, Some(40));
    assert_eq!(b1, None);
    let step_cut = [b0, b1].into_iter().flatten().min().or(Some(1_000));
    merge.release(step_cut, Record::time, &mut released);
    assert!(
        released.iter().all(|r| r.time().unwrap_or(0) <= 40),
        "migrated call on ring 1 overtook capped ring 0: {released:?}"
    );

    // Final (`every = true`) drain loops until no ring is capped, releasing Stack(200) before Call(205).
    loop {
        let b0 = pull_ring_chunk(&mut merge, 0, 4, || ring0.pop_front(), |_| {});
        let b1 = pull_ring_chunk(&mut merge, 1, 4, || ring1.pop_front(), |_| {});
        let step_cut = [b0, b1].into_iter().flatten().min();
        merge.release(step_cut, Record::time, &mut released);
        if step_cut.is_none() {
            break;
        }
    }

    let stack_pos = released
        .iter()
        .position(|r| matches!(r, Record::Stack(s) if s.entered == Some(200)))
        .expect("entry stack");
    let call_pos = released
        .iter()
        .position(|r| matches!(r, Record::Call(c) if c.entered == Some(200)))
        .expect("migrated exit call");
    assert!(
        stack_pos < call_pos,
        "stack at {stack_pos}, call at {call_pos}"
    );
}

#[test]
fn retiring_an_exited_process_preserves_its_deferred_perf_mappings() {
    struct NullSink;
    impl Sink for NullSink {
        fn event(&mut self, _: TraceEvent) {}
        fn in_flight(&mut self, _: &[crate::syscalls::InFlight]) {}
        fn counted(&mut self, _: crate::syscalls::stats::Folded) {}
    }

    let own = std::process::id();
    let pid = Pid::new(own);
    let exe = std::fs::read_link("/proc/self/exe").expect("this process's file");
    let mapped = perf::mappings(own)
        .expect("this process's mappings")
        .into_iter()
        .find(|m| m.executable && m.path == exe.as_os_str().as_encoded_bytes())
        .expect("executable mapping");

    let mut body = Vec::new();
    body.extend_from_slice(&own.to_le_bytes());
    body.extend_from_slice(&own.to_le_bytes());
    body.extend_from_slice(&mapped.start.to_le_bytes());
    body.extend_from_slice(&(mapped.end - mapped.start).to_le_bytes());
    body.extend_from_slice(&mapped.file_offset.to_le_bytes());
    let mut device = [0_u8; 24];
    device[8..16].copy_from_slice(&mapped.inode.to_le_bytes());
    body.extend_from_slice(&device);
    body.extend_from_slice(&4_u32.to_le_bytes());
    body.extend_from_slice(&0_u32.to_le_bytes());
    body.extend_from_slice(&mapped.path);
    body.push(0);
    while body.len() % 8 != 0 {
        body.push(0);
    }
    let mut sample_id = [0_u8; 32];
    sample_id[8..16].copy_from_slice(&123_456_u64.to_le_bytes());
    body.extend_from_slice(&sample_id);

    let total_len = u16::try_from(8 + body.len()).expect("record length");
    let mut raw = Vec::with_capacity(usize::from(total_len));
    raw.extend_from_slice(&10_u32.to_le_bytes());
    raw.extend_from_slice(&0_u16.to_le_bytes());
    raw.extend_from_slice(&total_len.to_le_bytes());
    raw.extend_from_slice(&body);

    let stacks = super::super::stacks::SharedStacks::default();
    let mut sink = NullSink;
    let mut reader = Reader {
        sink: &mut sink,
        follow: true,
        live: BTreeMap::new(),
        retiring: Vec::new(),
        traced: BTreeSet::from([own]),
        mapping_pids: BTreeSet::from([pid]),
        first: pid,
        end: None,
        entries: BTreeMap::new(),
        stacks: Some(stacks.clone()),
        pairs: Pairs::default(),
        layouts: None,
        v8_layouts: None,
        go_layouts: None,
        laid_out: BTreeSet::new(),
        checked_layout: BTreeSet::new(),
        mappings: Vec::new(),
        batch: Vec::new(),
        perf: Vec::new(),
        perf_deferred: raw,
        lost: [0; 5],
        untrusted: 0,
        unwinder: None,
        pending: std::collections::VecDeque::new(),
        merge: Merge::new(0),
        arrived: std::collections::VecDeque::new(),
        next_job: 0,
    };

    reader.retire_process(pid);
    let perf_records = reader.collect_perf_records();
    assert_eq!(perf_records.len(), 1);
    reader.apply_perf_range(&perf_records, 0, perf_records.len());

    let tracked = stacks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .processes()
        .contains(&pid);
    assert!(tracked);
}
