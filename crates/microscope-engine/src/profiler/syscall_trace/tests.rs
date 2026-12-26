use super::*;

#[test]
fn each_preset_records_its_level_and_ptrace_cannot_count() {
    use crate::target::capability::PlatformCapabilities;

    let linux = PlatformCapabilities::for_os(crate::TargetOs::Linux);
    let linux_levels: Vec<SyscallLevel> =
        [Preset::Production, Preset::Development, Preset::Maximum]
            .into_iter()
            .map(|preset| SyscallLevel::of_for(preset, &linux))
            .collect();
    assert_eq!(
        linux_levels,
        [
            SyscallLevel::Counts,
            SyscallLevel::Counts,
            SyscallLevel::Full
        ]
    );

    let macos = PlatformCapabilities::for_os(crate::TargetOs::Macos);
    let macos_levels: Vec<SyscallLevel> =
        [Preset::Production, Preset::Development, Preset::Maximum]
            .into_iter()
            .map(|preset| SyscallLevel::of_for(preset, &macos))
            .collect();
    assert_eq!(
        macos_levels,
        [SyscallLevel::Off, SyscallLevel::Off, SyscallLevel::Off]
    );

    let counting = SyscallOptions {
        level: SyscallLevel::Counts,
        engine: SyscallEngine::Ptrace,
        ..SyscallOptions::preset(Preset::Production)
    };
    assert!(counting.check().is_err());
    assert!(
        SyscallOptions {
            level: SyscallLevel::Calls,
            ..counting
        }
        .check()
        .is_ok()
    );
}

#[test]
fn a_trace_that_kept_no_calls_leaves_the_samples_span() {
    let shared = Mutex::new(Shared {
        events: VecDeque::new(),
        counted: VecDeque::new(),
        settings: Vec::new(),
        window: None,
        held_for: None,
        dropped: 0,
        flushing: false,
        flush_every: FLUSH_EVERY,
        last_flush: 0,
        trigger: None,
        saving: None,
        quiet_until: 0,
        blocked: Vec::new(),
        blocked_at: 0,
        cut_retained: Vec::new(),
    });
    let mut samples = CaptureBuilder::new();
    samples.setting("start", "5000000000");
    samples.setting("end", "9000000000");

    let capture = cut(&shared, None, &samples.finish(), Taken::Rest, false);
    assert_eq!(capture.span(), (5_000_000_000, 9_000_000_000));
}

#[test]
fn a_session_that_stops_cutting_drops_its_oldest_calls_as_lost() {
    use crate::capture::records::{AccountKind, NoteKind};

    let shared = Arc::new(Mutex::new(Shared {
        events: VecDeque::new(),
        counted: VecDeque::new(),
        settings: Vec::new(),
        window: None,
        held_for: Some(1000),
        dropped: 0,
        flushing: true,
        flush_every: FLUSH_EVERY,
        last_flush: 0,
        trigger: None,
        saving: None,
        quiet_until: 0,
        blocked: Vec::new(),
        blocked_at: 0,
        cut_retained: Vec::new(),
    }));
    let mut sink = Held {
        shared: Arc::clone(&shared),
        stacks: None,
        budget: Arc::default(),
        ready: None,
        filter: None,
        fds: FdTable::default(),
        launching: None,
        save_on: SaveOn::default(),
        quiet: 0,
        print: None,
        watched: false,
    };
    let signal = |time| TraceEvent::Signal {
        thread: crate::model::Tid::new(7),
        process: crate::model::Pid::new(7),
        time,
        signal: 10,
        code: None,
        sender: None,
        info: None,
        stack: None,
    };
    sink.event(signal(0));
    sink.event(TraceEvent::Lost {
        time: 500,
        count: 5,
        why: crate::syscalls::Loss::Capped,
    });
    sink.event(signal(1000));
    sink.event(signal(1600));
    sink.event(signal(2600));

    let mut samples = CaptureBuilder::new();
    samples.setting("start", "0");
    samples.setting("end", "3000");
    let capture = cut(&shared, None, &samples.finish(), Taken::Span, false);

    assert_eq!(capture.account(AccountKind::SyscallsLost as u32), 7);
    let signals: Vec<i64> = capture
        .syscall_notes
        .iter()
        .filter(|note| note.kind == NoteKind::Signal as u8)
        .map(|note| note.time)
        .collect();
    assert_eq!(signals, [1600, 2600]);
}

#[test]
fn prod_counts_collapse_threads_to_per_process_rows() {
    let mut folded = Folded::default();
    let call = SyscallId::new(crate::syscalls::Abi::X86_64, 0);
    let pid = crate::model::Pid::new(42);
    let mut s1 = crate::syscalls::stats::SyscallStats::default();
    s1.add(Outcome::Returned(10), Some(100), 10);
    let mut s2 = crate::syscalls::stats::SyscallStats::default();
    s2.add(Outcome::Returned(20), Some(300), 20);
    folded
        .by_call
        .insert((pid, crate::model::Tid::new(42), call), s1);
    folded
        .by_call
        .insert((pid, crate::model::Tid::new(43), call), s2);

    let shared = Mutex::new(Shared {
        events: VecDeque::new(),
        counted: VecDeque::from([(100, folded)]),
        settings: Vec::new(),
        window: None,
        held_for: None,
        dropped: 0,
        flushing: false,
        flush_every: FLUSH_EVERY,
        last_flush: 0,
        trigger: None,
        saving: None,
        quiet_until: 0,
        blocked: Vec::new(),
        blocked_at: 0,
        cut_retained: Vec::new(),
    });
    let samples = CaptureBuilder::new().finish();

    let prod = cut(&shared, None, &samples, Taken::Live, true);
    assert_eq!(prod.syscall_stats.len(), 1);
    assert_eq!(prod.syscall_stats.thread[0], crate::capture::records::NONE);
    assert_eq!(prod.syscall_stats.calls[0], 2);
    assert_eq!(prod.syscall_stats.bytes[0], 30);

    let dev = cut(&shared, None, &samples, Taken::Live, false);
    assert_eq!(dev.syscall_stats.len(), 2);
    assert!(
        dev.syscall_stats
            .thread
            .iter()
            .all(|&t| t != crate::capture::records::NONE)
    );
}

#[test]
fn only_calls_that_name_files_follow_descriptors() {
    let traced = |expression: &str| {
        let filter = Filter::parse(&[expression.to_owned()], &|_| None).expect("a filter");
        SyscallOptions {
            filter: Some((expression.to_owned(), filter)),
            ..SyscallOptions::preset(Preset::Development)
        }
        .traced()
    };
    let named = |name| SyscallId::named(crate::syscalls::Abi::X86_64, name).expect("a call");

    let exits = traced("trace=rt_sigprocmask,clone,clone3,wait4,exit,exit_group,kill");
    assert!(exits.contains(named("kill")));
    assert!(!exits.contains(named("openat")));

    for expression in ["trace=read", "trace=connect", "trace=unlink", "trace=pipe2"] {
        assert!(traced(expression).contains(named("dup2")), "{expression}");
    }
}

#[test]
fn levels_read_back_by_name() {
    for level in SyscallLevel::ALL {
        assert_eq!(level.name().parse::<SyscallLevel>(), Ok(level));
    }

    assert!("all".parse::<SyscallLevel>().is_err());
}

#[test]
fn launcher_exec_does_not_trigger_save_on_slow() {
    let pid = crate::model::Pid::new(42);
    let tid = crate::model::Tid::new(42);
    let shared = Arc::new(Mutex::new(Shared {
        events: VecDeque::new(),
        counted: VecDeque::new(),
        settings: Vec::new(),
        window: Some(10_000_000_000),
        held_for: None,
        dropped: 0,
        flushing: false,
        flush_every: FLUSH_EVERY,
        last_flush: 0,
        trigger: None,
        saving: None,
        quiet_until: 0,
        blocked: Vec::new(),
        blocked_at: 0,
        cut_retained: Vec::new(),
    }));
    let mut sink = Held {
        shared: Arc::clone(&shared),
        stacks: None,
        budget: Arc::default(),
        ready: None,
        filter: None,
        fds: FdTable::default(),
        launching: Some(pid),
        save_on: SaveOn {
            slow: Some(Duration::from_millis(25)),
            errnos: Vec::new(),
        },
        quiet: 10_000_000_000,
        print: None,
        watched: false,
    };
    let slow_call = |name: &str, entered_ms: u64, exited_ms: u64| {
        TraceEvent::Call(SyscallEvent {
            thread: tid,
            process: pid,
            call: SyscallId::named(crate::syscalls::Abi::X86_64, name).expect("syscall"),
            args: [0; 6],
            captured: Vec::new(),
            outcome: Outcome::Returned(0),
            entered: Some(entered_ms * 1_000_000),
            exited: Some(exited_ms * 1_000_000),
            stack: None,
            flags: crate::syscalls::EventFlags::default(),
        })
    };

    sink.event(slow_call("execve", 0, 200));
    assert_eq!(lock(&shared).trigger, None);

    sink.event(slow_call("clock_nanosleep", 210, 245));
    assert_eq!(
        lock(&shared).trigger.as_deref(),
        Some("clock_nanosleep took 35.0 ms")
    );
}

#[test]
fn dropping_a_trace_joins_its_reader_thread_before_returning() {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let exited = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&exited);
    let (stop_seen_tx, stop_seen_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let helper = std::thread::spawn(move || {
        stop_seen_rx.recv().expect("stop observed");
        release_tx.send(()).expect("release reader");
    });
    let (_, ended) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            std::thread::yield_now();
        }
        stop_seen_tx.send(()).expect("announce stop");
        release_rx.recv().expect("wait for helper");
        done.store(true, Ordering::SeqCst);
        Ok(())
    });

    let trace = SyscallTrace {
        stop,
        thread: Some(thread),
        ended: Mutex::new(ended),
        shared: Arc::new(Mutex::new(Shared {
            events: VecDeque::new(),
            counted: VecDeque::new(),
            settings: Vec::new(),
            window: None,
            held_for: None,
            dropped: 0,
            flushing: false,
            flush_every: FLUSH_EVERY,
            last_flush: 0,
            trigger: None,
            saving: None,
            quiet_until: 0,
            blocked: Vec::new(),
            blocked_at: 0,
            cut_retained: Vec::new(),
        })),
        stacks: None,
        level: SyscallLevel::Calls,
        engine: SyscallEngine::Bpf,
        budget: Arc::default(),
        per_process: false,
    };

    drop(trace);
    assert!(exited.load(Ordering::SeqCst));
    helper.join().expect("helper finishes");
}

#[test]
fn cut_releases_shared_lock_while_symbolizing_stacks() {
    let pid = crate::model::Pid::new(42);
    let signal = |time, with_stack: bool| TraceEvent::Signal {
        thread: crate::model::Tid::new(42),
        process: pid,
        time,
        signal: 10,
        code: None,
        sender: None,
        info: None,
        stack: with_stack.then(|| crate::syscalls::CallStack {
            addresses: Arc::from([0x1000_u64]),
            truncated: None,
            interpreted: Arc::from([]),
        }),
    };

    let shared = Arc::new(Mutex::new(Shared {
        events: VecDeque::from([signal(1000, true)]),
        counted: VecDeque::new(),
        settings: Vec::new(),
        window: Some(10_000),
        held_for: None,
        dropped: 0,
        flushing: false,
        flush_every: FLUSH_EVERY,
        last_flush: 0,
        trigger: None,
        saving: None,
        quiet_until: 0,
        blocked: Vec::new(),
        blocked_at: 0,
        cut_retained: Vec::new(),
    }));
    let stacks: SharedStacks = Arc::new(Mutex::new(stacks::Stacks::default()));

    let mut samples = CaptureBuilder::new();
    samples.setting("start", "0");
    samples.setting("end", "5000");
    let samples = samples.finish();

    // Hold `stacks` so `cut()` blocks inside `SyscallCapture::event` while symbolizing.
    let stacks_guard = stacks.lock().unwrap_or_else(PoisonError::into_inner);
    let shared_for_cut = Arc::clone(&shared);
    let stacks_for_cut = Arc::clone(&stacks);
    let cut_thread = std::thread::spawn(move || {
        cut(
            &shared_for_cut,
            Some(&stacks_for_cut),
            &samples,
            Taken::Span,
            false,
        )
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut reader_unblocked = false;
    while std::time::Instant::now() < deadline {
        if let Ok(mut guard) = shared.try_lock()
            && guard.cut_retained == [pid]
        {
            guard.events.push_back(signal(2000, false));
            reader_unblocked = true;
            break;
        }
        std::thread::yield_now();
    }
    drop(stacks_guard);
    let capture = cut_thread.join().expect("cut finishes");

    assert!(
        reader_unblocked,
        "cut() must release shared.lock() before acquiring stacks.lock()"
    );
    assert!(lock(&shared).cut_retained.is_empty());
    assert_eq!(lock(&shared).events.len(), 2);
    let times: Vec<i64> = capture
        .syscall_notes
        .iter()
        .filter(|note| note.kind == crate::capture::records::NoteKind::Signal as u8)
        .map(|note| note.time)
        .collect();
    assert_eq!(times, [1000]);
}
