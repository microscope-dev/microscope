#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[test]
fn empty_discovery_preserves_specific_problems_and_counts_unlocated_tasks() {
    let mut snapshot = super::Snapshot::default();
    snapshot.note_empty_tasks(1);
    assert!(
        snapshot.notes.is_empty(),
        "a running task may have no object or wait"
    );

    snapshot
        .problems
        .push("tokio's context is unreadable".into());
    snapshot.note_empty_tasks(0);
    assert_eq!(snapshot.problems, ["tokio's context is unreadable"]);
    assert!(snapshot.notes.is_empty());

    snapshot.problems.clear();
    snapshot.note_empty_tasks(0);
    snapshot.note_empty_tasks(0);
    assert!(snapshot.problems.is_empty());
    assert_eq!(snapshot.notes.len(), 1);
    assert!(snapshot.notes[0].contains("no tasks were discovered"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_live_task_snapshot_without_a_discoverable_runtime_says_so() {
    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/basic");
    let info = crate::debug_info::load_module(
        &program,
        crate::ModuleImageId::new(0),
        &crate::debug_info::DebugFileSearch::default(),
    )
    .unwrap();
    let loaded = crate::LoadedModule {
        id: crate::ModuleId::new(0),
        image: info.image.id(),
        load_bias: crate::LoadBias::default(),
        window: None,
    };
    let modules = [(loaded, info)];
    let mut snapshotter = super::Snapshotter::with_access(
        super::ProcessAccess::from_pid(std::process::id()),
        &program,
        &crate::DebugFileOptions::default(),
    )
    .unwrap();
    for tasks in [false, true] {
        let super::Live::Taken(snapshot) = snapshotter.take_live(
            super::Reads {
                tasks,
                threads: false,
            },
            &modules,
            &[],
        ) else {
            panic!("the test process is alive");
        };
        assert!(snapshot.located.is_empty());
        assert!(snapshot.waiting.is_empty());
        assert!(snapshot.problems.is_empty(), "{snapshot:?}");
        assert_eq!(snapshot.notes.len(), usize::from(tasks), "{snapshot:?}");
        if tasks {
            assert!(snapshot.notes[0].contains("no tasks were discovered"));
        }
    }
}

#[test]
fn a_stop_read_through_blocks_keeps_what_it_read() {
    use crate::runtime_model::{RuntimeStop, StopMemory};
    let mut buffer = vec![1_u8; 8192];
    let at = buffer.as_ptr() as u64 + 100;
    let access = super::ProcessAccess::from_pid(std::process::id());
    let bias = crate::LoadBias::default();
    let read = |stop: &super::LiveStop<'_>| {
        let mut byte = [0];
        match stop.memory() {
            Some(blocks) => {
                let copied = blocks
                    .copy(at, &mut byte, |start, block| {
                        Ok::<_, ()>(stop.read(start, block))
                    })
                    .expect("no error");
                assert_eq!(copied, Some(1));
            }
            None => assert!(stop.read(crate::VirtualAddress::new(at), &mut byte)),
        }
        byte[0]
    };

    let blocks = StopMemory::with_block(4096);
    let through = super::LiveStop::with_access(access.clone(), bias).through(&blocks);
    assert_eq!(read(&through), 1);
    buffer[100] = 2;
    std::hint::black_box(&buffer);
    assert_eq!(read(&through), 1, "kept from the first read");
    assert_eq!(read(&super::LiveStop::with_access(access.clone(), bias)), 2);
    let afresh = StopMemory::with_block(4096);
    assert_eq!(
        read(&super::LiveStop::with_access(access, bias).through(&afresh)),
        2
    );
}

#[cfg(target_os = "linux")]
fn blocked() -> (std::thread::JoinHandle<()>, std::os::fd::OwnedFd, u32) {
    let (ready, started) = std::sync::mpsc::channel();
    let (reader, writer) = nix::unistd::pipe().unwrap();
    let thread = std::thread::spawn(move || {
        ready
            .send(u32::try_from(nix::unistd::gettid().as_raw()).unwrap())
            .unwrap();
        let mut byte = [0];
        let _ = nix::unistd::read(&reader, &mut byte);
    });
    let tid = started.recv_timeout(Duration::from_secs(20)).unwrap();
    (thread, writer, tid)
}

#[test]
fn a_thread_that_ran_between_the_checks_reads_is_seen_to_have_run() {
    use std::cell::Cell;

    struct Woke {
        reads: Cell<u32>,
        asleep: crate::backend::Asleep,
    }
    impl Woke {
        fn ran(&self) -> bool {
            let ran = self.reads.get() > 0;
            self.reads.set(self.reads.get() + 1);
            ran
        }
    }
    impl super::ThreadState for Woke {
        fn asleep(&self) -> std::io::Result<Option<crate::backend::Asleep>> {
            self.ran();
            Ok(Some(self.asleep.clone()))
        }

        fn switches(&self) -> std::io::Result<(u64, u64)> {
            Ok(if self.ran() { (6, 1) } else { (5, 1) })
        }
    }

    let asleep = crate::backend::Asleep::from_record(
        b"0 0x3 0x7ffd0000 0x1 0x0 0x0 0x0 0x7ffc0000 0x7f0000001234\n",
    )
    .unwrap();
    let kept = (asleep.clone(), (5, 1));
    let thread = Woke {
        reads: Cell::new(0),
        asleep,
    };
    let now = super::quiet_state(&thread).unwrap();
    assert_eq!(now.0, kept.0, "asleep in the same call");
    assert_ne!(now, kept, "a thread that ran reuses its stale frames");
}

#[cfg(target_os = "linux")]
#[test]
fn the_files_of_a_thread_that_exited_are_dropped_and_opened_again() {
    let pid = std::process::id();
    let (thread, writer, tid) = blocked();
    let mut files = super::ThreadsFiles::new();
    super::keep_files(&mut files, pid, &[tid], super::MOST_KEPT_THREADS);
    assert!(files[&tid].switches().is_ok());

    drop(writer);
    thread.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let error = loop {
        match files[&tid].asleep() {
            Err(error) => break error,
            Ok(asleep) => assert_eq!(asleep, None, "asleep as it exits"),
        }
        assert!(Instant::now() < deadline, "the thread never went away");
        std::thread::yield_now();
    };
    assert_eq!(error.raw_os_error(), Some(nix::libc::ESRCH), "{error}");

    super::keep_files(&mut files, pid, &[tid], super::MOST_KEPT_THREADS);
    assert!(!files.contains_key(&tid), "kept the files of a thread gone");

    let (thread, writer, tid) = blocked();
    super::keep_files(&mut files, pid, &[tid], super::MOST_KEPT_THREADS);
    assert!(files.contains_key(&tid));
    drop(writer);
    thread.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::fs::metadata(format!("/proc/{pid}/task/{tid}")).is_ok() {
        assert!(Instant::now() < deadline, "the thread never went away");
        std::thread::yield_now();
    }
    super::keep_files(&mut files, pid, &[tid], super::MOST_KEPT_THREADS);
    assert!(!files.contains_key(&tid), "kept the files of a thread gone");
}

#[cfg(target_os = "linux")]
#[test]
fn files_are_kept_for_so_many_threads_as_they_stay() {
    let pid = std::process::id();
    let threads: Vec<_> = (0..3).map(|_| blocked()).collect();
    let mut tids: Vec<u32> = threads.iter().map(|&(_, _, tid)| tid).collect();
    tids.sort_unstable();
    let mut files = super::ThreadsFiles::new();
    super::keep_files(&mut files, pid, &tids, 2);
    assert_eq!(files.keys().copied().collect::<Vec<_>>(), tids[..2]);
    super::keep_files(&mut files, pid, &tids[1..], 2);
    assert_eq!(files.keys().copied().collect::<Vec<_>>(), tids[1..]);
    for (thread, writer, _) in threads {
        drop(writer);
        thread.join().unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn files_opened_for_one_read_are_of_the_thread_found() {
    let pid = std::process::id();
    let (thread, writer, tid) = blocked();
    let start = super::thread_start(pid, tid);
    assert!(super::open_unkept(pid, tid, start).is_ok());
    let other = start.map(|start| start + 1);
    assert_eq!(
        super::open_unkept(pid, tid, other).unwrap_err().as_ref(),
        super::EXITED
    );
    drop(writer);
    thread.join().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_live_thread_with_a_non_utf8_comm_is_not_mistaken_for_an_exited_process() {
    let original = nix::sys::prctl::get_name().unwrap();
    let name = c"microscope_\xff";
    nix::sys::prctl::set_name(name).unwrap();
    let thread = u32::try_from(nix::unistd::gettid().as_raw()).unwrap();
    let exited = super::exited(thread);
    nix::sys::prctl::set_name(&original).unwrap();
    assert!(!exited, "invalid UTF-8 in comm does not imply process exit");
}

#[cfg(target_os = "linux")]
use super::{Live, Snapshotter};

#[cfg(target_os = "linux")]
fn zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| Some(stat[stat.rfind(')')? + 2..].starts_with('Z')))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
#[test]
fn a_live_snapshot_of_an_exited_process_says_it_exited() {
    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/basic");
    let mut child = std::process::Command::new(&program)
        .spawn()
        .expect("start the program");
    let pid = child.id();
    let mut snapshotter = Snapshotter::with_access(
        super::ProcessAccess::from_pid(pid),
        &program,
        &crate::DebugFileOptions::default(),
    )
    .expect("read the program");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !zombie(pid) {
        assert!(Instant::now() < deadline, "the program never exited");
        std::thread::yield_now();
    }

    let reads = super::Reads {
        tasks: true,
        threads: true,
    };
    let live = snapshotter.take_live(reads, &[], &[]);
    child.wait().expect("reap the program");
    assert!(matches!(live, Live::Exited), "{live:?}");
}
