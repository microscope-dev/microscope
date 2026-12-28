use rayon::prelude::*;

use super::super::jit::JitCode;
use super::super::tasks::Snapshot;
use super::*;
#[cfg(target_os = "linux")]
use crate::backend::mapped_executable_paths;
use crate::backend::perf;
use crate::capture::records::{FrameKind, NONE};
use crate::process_atlas::uncover;
use crate::{CodeRole, LoadBias, ModuleId};

mod moments;

#[test]
fn command_is_read_from_argv_at_a_comm_or_fork_before_any_sample() {
    let pid = Pid::new(std::process::id());
    let expected = crate::backend::process_cmdline(crate::ProcessId::new(u64::from(pid.get())))
        .unwrap()
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    let time = super::super::session::monotonic();
    let records = [
        decode::Record::Comm {
            pid,
            tid: pid.leader(),
            name: b"test runner",
            exec: true,
            time,
        },
        decode::Record::Fork {
            pid,
            ppid: Pid::new(1),
            tid: pid.leader(),
            ptid: Tid::new(1),
            time,
        },
    ];

    for record in records {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.process(record);
        let profile = super::super::Profile::from_capture(processor.finish());
        assert_eq!(profile.command(0), Some(expected.as_str()));
        assert_eq!(
            profile.command_identity(0),
            Some(super::super::CommandIdentity::Argv(&expected))
        );
    }
}

#[test]
fn command_from_before_exec_is_not_kept_when_the_new_program_is_gone() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let pid = Pid::new(u32::MAX);
    let process = processor.sink.builder.process(pid, 1_000);
    processor
        .sink
        .builder
        .setting(&super::super::command_setting(process), "old program --old");
    processor.sink.builder.setting(
        &super::super::arguments_setting(process),
        r#"["old program","--old"]"#,
    );
    processor.process(decode::Record::Comm {
        pid,
        tid: pid.leader(),
        name: b"new program",
        exec: true,
        time: 2_000,
    });
    let profile = super::super::Profile::from_capture(processor.finish());
    assert_eq!(profile.command(process), None);
    assert_eq!(profile.inspect().processes[process as usize].command, None);
    let read = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
        .unwrap()
        .profile;
    assert_eq!(
        read.command_identity(process),
        Some(super::super::CommandIdentity::Comm("new program"))
    );
}

#[test]
fn command_identity_uses_only_the_process_or_leader_comm() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let pid = Pid::new(u32::MAX);
    processor.process(decode::Record::Comm {
        pid,
        tid: Tid::new(123),
        name: b"worker role",
        exec: false,
        time: 1_000,
    });
    let worker_only = super::super::Profile::from_capture(processor.snapshot());
    assert_eq!(worker_only.command_identity(0), None);

    processor.process(decode::Record::Comm {
        pid,
        tid: pid.leader(),
        name: b"truncated-comm-",
        exec: false,
        time: 2_000,
    });
    let profile = super::super::Profile::from_capture(processor.finish());
    let read = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
        .unwrap()
        .profile;
    assert_eq!(read.command(0), None);
    assert_eq!(
        read.command_identity(0),
        Some(super::super::CommandIdentity::Comm("truncated-comm-"))
    );
    assert_eq!(read.command_identity(1), None);
}

#[test]
fn command_identity_of_a_fork_without_exec_uses_the_inherited_leader_comm() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let parent = Pid::new(u32::MAX - 1);
    let child = Pid::new(u32::MAX);
    processor.process(decode::Record::Comm {
        pid: parent,
        tid: parent.leader(),
        name: b"parent name",
        exec: true,
        time: 1_000,
    });
    processor.process(decode::Record::Fork {
        pid: child,
        ppid: parent,
        tid: child.leader(),
        ptid: parent.leader(),
        time: 2_000,
    });
    let profile = super::super::Profile::from_capture(processor.finish());
    assert_eq!(profile.command(1), None);
    assert_eq!(
        profile.command_identity(1),
        Some(super::super::CommandIdentity::Comm("parent name"))
    );
}

#[test]
fn command_is_refreshed_at_the_first_sample_only() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let pid = Pid::new(std::process::id());
    let time = super::super::session::monotonic();
    processor.process(decode::Record::Comm {
        pid,
        tid: pid.leader(),
        name: b"test runner",
        exec: true,
        time,
    });
    processor.sink.builder.setting("command 0", "earlier argv");

    let mut bytes = 9_u32.to_le_bytes().to_vec();
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes.extend_from_slice(&80_u16.to_le_bytes());
    for word in [
        0,
        0,
        u64::from(pid.get()) * 0x1_0000_0001,
        time,
        0,
        1,
        0,
        0,
        0,
    ] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    processor.process(decode::next(&bytes).unwrap().unwrap().0);
    let profile = super::super::Profile::from_capture(processor.snapshot());
    assert!(profile.command(0).is_some());
    assert_ne!(profile.command(0), Some("earlier argv"));

    processor.sink.builder.setting("command 0", "later argv");
    processor.process(decode::next(&bytes).unwrap().unwrap().0);
    let profile = super::super::Profile::from_capture(processor.finish());
    assert_eq!(profile.command(0), Some("later argv"));
}

#[test]
fn the_recorder_cpu_counts_the_loaders_and_every_other_thread() {
    let processor = Processor::new(DebugFileSearch::default(), 64);
    let burn = |_| {
        let began = thread_cpu();
        while thread_cpu().saturating_sub(began) < std::time::Duration::from_millis(30) {}
    };
    crate::pool::install(|| (0..4).into_par_iter().for_each(burn)).expect("the pool");
    std::thread::spawn(move || burn(0))
        .join()
        .expect("the thread");

    let profile = super::super::Profile::from_capture(processor.finish());
    let (used, _) = profile.recorder_cpu();
    assert!(used >= 140_000_000, "{used} ns");
}

fn mapping(step: u32, start: usize, pages: usize, image: u32) -> Mapped {
    Mapped {
        start: start as u64 * 4096,
        end: (start + pages) as u64 * 4096,
        image: image as usize,
        loaded: LoadedModule {
            id: ModuleId::new(step),
            image: ModuleImageId::new(image),
            load_bias: LoadBias::new(u64::from(step) * 0x1000),
            window: None,
        },
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// After any mappings, each page is in the module of the last
    /// mapping that covered it, in a piece of the same image and bias;
    /// the pieces are apart, none empty; and a mapping keeps the order
    /// of the pieces it leaves, which a copy's place first relies on.
    #[test]
    fn a_mapping_leaves_each_page_to_the_last_that_covered_it(
        steps in proptest::collection::vec((0..48_usize, 1..20_usize, 0..3_u32), 1..16),
    ) {
        use proptest::prelude::*;
        let mut mapped: Vec<Mapped> = Vec::new();
        let mut last: Vec<Option<u32>> = vec![None; 48];

        for (step, &(start, pages, image)) in (0..).zip(&steps) {
            let end = (start + pages).min(48);
            let before: Vec<u32> = mapped.iter().map(|piece| piece.loaded.id.get()).collect();
            uncover(&mut mapped, start as u64 * 4096, end as u64 * 4096);

            let mut after: Vec<u32> = mapped.iter().map(|piece| piece.loaded.id.get()).collect();
            after.dedup();
            let mut order = before.iter();
            prop_assert!(after.iter().all(|id| order.any(|earlier| earlier == id)), "{:?} then {:?}", before, after);

            mapped.push(mapping(step, start, end - start, image));
            for page in &mut last[start..end] {
                *page = Some(step);
            }
        }

        prop_assert!(mapped.iter().all(|piece| piece.start < piece.end));

        for (page, last) in last.iter().enumerate() {
            let address = page as u64 * 4096;
            let holding: Vec<&Mapped> = mapped
                .iter()
                .filter(|piece| piece.start <= address && address < piece.end)
                .collect();
            let expected = last.map(|step| {
                let piece = mapping(step, 0, 1, steps[step as usize].2);
                (piece.image, piece.loaded)
            });
            prop_assert!(holding.len() <= 1, "page {} is in {:?}", page, holding);
            prop_assert_eq!(holding.first().map(|piece| (piece.image, piece.loaded)), expected, "page {}", page);
        }
    }
}

#[test]
fn task_snapshot_notes_are_kept_without_counting_as_failures() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let pid = Pid::new(7);
    processor.task_snapshot(
        pid,
        (1_000, 1_100),
        100,
        &Snapshot {
            notes: vec!["first note".to_owned(), "second note".to_owned()],
            ..Snapshot::default()
        },
    );
    processor.live_task_snapshot(
        pid,
        (2_000, 2_100),
        100,
        &Snapshot {
            notes: vec!["live note".to_owned()],
            problems: vec!["read failed".to_owned()],
            ..Snapshot::default()
        },
    );
    let profile = super::super::Profile::from_capture(processor.finish());
    let profile = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
        .unwrap()
        .profile;
    assert_eq!(profile.task_snapshots(), (2, 100, 1));
    assert_eq!(
        profile.task_snapshot_problems(),
        [
            (1_000, "first note".to_owned()),
            (1_000, "second note".to_owned()),
            (2_000, "live note".to_owned()),
            (2_000, "read failed".to_owned()),
        ]
    );
}

#[test]
fn changed_threads_keep_their_time_and_ids_without_counting_as_failures() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let pid = Pid::new(7);
    processor.live_task_snapshot(
        pid,
        (1_000, 1_100),
        100,
        &Snapshot {
            changed: 3,
            changed_threads: vec![12, 34],
            ..Snapshot::default()
        },
    );
    processor.live_task_snapshot(pid, (2_000, 2_100), 100, &Snapshot::default());
    processor.live_task_snapshot(
        pid,
        (3_000, 3_100),
        100,
        &Snapshot {
            changed: 1,
            changed_threads: vec![56],
            problems: vec!["first problem".to_owned(), "second problem".to_owned()],
            ..Snapshot::default()
        },
    );
    let profile = super::super::Profile::from_capture(processor.finish());
    let profile = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
        .unwrap()
        .profile;
    assert_eq!(profile.live_snapshots(), (3, 4, 4));
    assert_eq!(profile.task_snapshots(), (3, 0, 2));
    assert_eq!(
        profile.task_snapshot_problems(),
        [
            (1_000, "threads changed while read: 12, 34".to_owned()),
            (3_000, "threads changed while read: 56".to_owned()),
            (3_000, "first problem, and 1 more".to_owned()),
        ]
    );
}

#[test]
fn a_thread_whose_return_was_dropped_has_no_interval() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let (exited, napper, living, sleeper) =
        (Pid::new(100), Tid::new(101), Pid::new(200), Tid::new(201));
    for record in [
        decode::Record::Fork {
            pid: exited,
            ppid: Pid::new(1),
            tid: exited.leader(),
            ptid: Tid::new(1),
            time: 1_000,
        },
        decode::Record::Fork {
            pid: exited,
            ppid: exited,
            tid: napper,
            ptid: exited.leader(),
            time: 2_000,
        },
        decode::Record::Fork {
            pid: living,
            ppid: Pid::new(1),
            tid: living.leader(),
            ptid: Tid::new(1),
            time: 2_000,
        },
        decode::Record::Fork {
            pid: living,
            ppid: living,
            tid: sleeper,
            ptid: living.leader(),
            time: 2_000,
        },
        decode::Record::Switch {
            pid: exited,
            tid: napper,
            out: true,
            preempted: false,
            time: 3_000,
        },
        decode::Record::Switch {
            pid: living,
            tid: sleeper,
            out: true,
            preempted: false,
            time: 4_000,
        },
        decode::Record::Exit {
            pid: exited,
            tid: exited.leader(),
            time: 9_000,
        },
    ] {
        processor.process(record);
    }

    processor.exited(exited);
    let profile = super::super::Profile::from_capture(processor.finish());

    let intervals: Vec<_> = profile
        .off_cpu()
        .iter()
        .map(|interval| (interval.tid, interval.time, interval.duration))
        .collect();
    assert_eq!(intervals, [(sleeper.get(), 4_000, 5_000)]);
}

#[test]
fn a_mapping_over_part_of_a_module_leaves_the_rest_of_it() {
    use object::{Object, ObjectSegment};
    use std::os::unix::fs::MetadataExt;

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/libcrash.so")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let data = std::fs::read(&path).expect("read the library");
    let file = object::File::parse(data.as_slice()).expect("an ELF file");
    let (offset, size) = file
        .segments()
        .find(|segment| {
            matches!(
                segment.flags(),
                object::SegmentFlags::Elf { p_flags } if p_flags & object::elf::PF_X != 0
            )
        })
        .map(|segment| segment.file_range())
        .expect("an executable segment");
    let (offset, length) = (offset & !0xfff, (size + 0x2fff) & !0xfff);
    let start = 0x7f00_0000_0000 + offset;
    let pid = Pid::new(7);
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let inode = std::fs::metadata(&path).expect("the library's inode").ino();
    let path = path.as_os_str().as_encoded_bytes().to_vec();

    processor.process(decode::Record::Mmap(decode::Mmap {
        pid,
        start,
        length,
        file_offset: offset,
        inode: Some(inode),
        executable: true,
        path: &path,
        time: 1_000,
    }));
    let module = processor.modules.processes[&pid].mapped.clone();
    assert_eq!(module.len(), 1, "{module:?}");
    let modules = processor.modules.processes[&pid].mappings;

    let jit = |time| decode::Mmap {
        pid,
        start: 0x7e00_0000_0000,
        length: 0x1000,
        file_offset: 0,
        inode: None,
        executable: true,
        path: b"//anon",
        time,
    };
    processor.process(decode::Record::Mmap(jit(1_100)));
    let object = crate::profiler::jit::tests::test_jit_image(0x7e00_0000_0000, 64);
    processor.jit_object_module(
        pid,
        1_200,
        &JitCode {
            start: 0x7e00_0000_0000,
            end: 0x7e00_0000_0040,
            path: "[jit]".to_owned(),
            bytes: object.into(),
        },
    );
    processor.process(decode::Record::Mmap(jit(1_300)));
    assert_eq!(processor.modules.processes[&pid].mappings, modules);

    processor.process(decode::Record::Mmap(decode::Mmap {
        pid,
        start: start + 0x1000,
        length: 0x1000,
        file_offset: 0,
        inode: None,
        executable: false,
        path: b"//anon",
        time: 2_000,
    }));
    assert_ne!(processor.modules.processes[&pid].mappings, modules);
    let pieces = processor.modules.processes[&pid]
        .mapped
        .iter()
        .filter(|mapped| mapped.start >= 0x7f00_0000_0000)
        .map(|mapped| (mapped.start, mapped.end, mapped.image, mapped.loaded))
        .collect::<Vec<_>>();
    let (image, loaded) = (module[0].image, module[0].loaded);
    assert_eq!(
        pieces,
        [
            (start, start + 0x1000, image, loaded),
            (start + 0x2000, start + length, image, loaded),
        ]
    );
}

#[test]
fn code_a_live_read_found_in_no_mapping_is_mapped() {
    use std::io::BufRead as _;

    struct Killed(std::process::Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let node = std::path::Path::new(
        &std::env::var_os("MICROSCOPE_NODE").expect("MICROSCOPE_NODE; run in the dev shell"),
    )
    .join("26/node");
    let mut child = Killed(
        std::process::Command::new(node)
            .args([
                "-e",
                "process.stdout.write('ready\\n'); \
                 Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 60000)",
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("run node"),
    );
    let stdout = child.0.stdout.take().expect("its output");
    let (sent, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let line = std::io::BufReader::new(stdout).lines().next();
        let _ = sent.send(line);
    });
    let line = ready
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("node says it is ready");
    assert_eq!(line.map(Result::ok), Some(Some("ready".to_owned())));
    let pid = Pid::new(child.0.id());

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let mappings = perf::mappings(pid.get()).expect("node's mappings");
    let mut anonymous = Vec::new();
    for mapping in &mappings {
        let mmap = decode::Mmap {
            pid,
            start: mapping.start,
            length: mapping.end - mapping.start,
            file_offset: mapping.file_offset,
            inode: Some(mapping.inode),
            executable: mapping.executable,
            path: &mapping.path,
            time: 1_000,
        };
        if crate::target::perf_types::is_anonymous_code(&mmap) {
            anonymous.push(mapping.start..mapping.end);
        } else {
            processor.mmap(&mmap);
        }
    }
    let code = anonymous
        .iter()
        .max_by_key(|range| range.end - range.start)
        .expect("V8 maps anonymous code")
        .start
        + 0x10;
    let covers = |processor: &Processor| {
        processor
            .mapped_code(pid)
            .iter()
            .any(|piece| piece.start <= code && code < piece.end)
    };
    assert!(!covers(&processor), "mapped before any read found it");

    processor.map_live_code(pid, 2_000, &[code]);
    processor.ingest(&[], Some(1_999));
    assert!(
        !covers(&processor),
        "mapped before every record before the read was processed"
    );
    processor.ingest(&[], Some(2_000));
    assert!(
        covers(&processor),
        "a live read's frame at {code:#x} is still in no mapping"
    );
}

#[test]
fn a_module_whose_mapping_record_was_lost_is_found_in_the_process() {
    use std::io::{BufRead as _, Write as _};

    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/probes")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let mut child = std::process::Command::new(&program)
        .arg("defines")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the program");
    let pid = Pid::new(child.id());

    let mut names = child.stdin.take().expect("its input");
    let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
    writeln!(names, "ready").expect("name a site");
    lines.next().expect("a site").expect("its line");
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let comm = |time| decode::Record::Comm {
        pid,
        tid: Tid::new(pid.get()),
        name: b"probes",
        exec: false,
        time,
    };

    processor.process(comm(1_000));
    processor.process(decode::Record::Lost {
        count: 1,
        time: 2_000,
    });
    processor.process(comm(3_000));
    let early = processor.found_probes(pid).found.len();

    processor.ingest(&[], None);
    let found = processor.found_probes(pid).found;
    let mapped = processor.modules.processes[&pid].mapped.len();

    processor.process(decode::Record::Lost {
        count: 1,
        time: super::super::session::monotonic(),
    });
    processor.ingest(&[], None);
    let again = (
        processor.found_probes(pid).found.len(),
        processor.modules.processes[&pid].mapped.len(),
    );

    drop(names);
    child.wait().expect("its exit");
    assert_eq!(early, 0, "mapped before the records before the read");
    assert_eq!(
        found
            .iter()
            .map(|found| std::path::Path::new(&*found.path))
            .collect::<Vec<_>>(),
        [program.as_path()]
    );
    assert!(mapped > 0);
    assert_eq!(again, (0, mapped), "a known mapping was mapped again");
}

#[test]
fn a_perf_maps_module_reads_the_map_again_for_code_it_does_not_name() {
    #[repr(align(64))]
    struct Code([u8; 64]);
    static CODE: Code = Code([0xcc; 64]);
    struct Removed(String);
    impl Drop for Removed {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let own = std::process::id();
    let (pid, tid) = (Pid::new(own), Tid::new(own));
    let start = CODE.0.as_ptr() as u64;
    let path = format!("/tmp/perf-{own}.map");
    std::fs::write(&path, format!("{start:x} 10 a\n")).expect("write the map");
    let _removed = Removed(path.clone());

    let sample = |address: u64, time: u64| sample_record(own, address, time);

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let now = super::super::session::monotonic();
    processor.process(decode::Record::Fork {
        pid,
        ppid: Pid::new(1),
        tid,
        ptid: Tid::new(1),
        time: now,
    });
    let anonymous = perf::Mapped {
        start,
        end: start + 64,
        file_offset: 0,
        inode: 0,
        executable: true,
        writable: false,
        path: b"//anon".to_vec(),
    };
    let mut records = mmap_record(own, &anonymous, now + 1);
    records.extend(sample(start + 8, now + 2));
    processor.ingest(&records, None);

    let mut map = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open the map");
    std::io::Write::write_all(&mut map, format!("{:x} 10 b\n", start + 0x20).as_bytes())
        .expect("append to the map");
    let later = super::super::session::monotonic() + 1_000_000_000;
    processor.ingest(&sample(start + 0x28, later), None);

    let profile = super::super::Profile::from_capture(processor.finish());
    let leaves: Vec<Option<String>> = profile
        .stacks()
        .into_iter()
        .map(|stack| stack.functions.first().cloned())
        .collect();
    assert_eq!(leaves, [Some("a".to_owned()), Some("b".to_owned())]);
}

#[test]
fn code_named_from_a_perf_map_after_the_run_keeps_its_role() {
    #[repr(align(64))]
    struct Code([u8; 128]);
    static CODE: Code = Code([0xcc; 128]);
    struct Removed(String);
    impl Drop for Removed {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let own = std::process::id();
    let (pid, tid) = (Pid::new(own), Tid::new(own));
    let start = CODE.0.as_ptr() as u64;
    let path = format!("/tmp/perf-{own}.map");
    let map = format!("{start:x} 10 a\n{:x} 40 JS:^spin busy.js:1:1\n", start + 64);
    std::fs::write(&path, map).expect("write the map");
    let _removed = Removed(path);

    // Only the first half's mapping is recorded, as when V8 runs new code before its mmap
    // is read, so the second half is named from the map only once the run is over.
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let now = super::super::session::monotonic();
    processor.process(decode::Record::Fork {
        pid,
        ppid: Pid::new(1),
        tid,
        ptid: Tid::new(1),
        time: now,
    });
    let anonymous = perf::Mapped {
        start,
        end: start + 64,
        file_offset: 0,
        inode: 0,
        executable: true,
        writable: false,
        path: b"//anon".to_vec(),
    };
    let mut records = mmap_record(own, &anonymous, now + 1);
    records.extend(sample_record(own, start + 8, now + 2));
    records.extend(sample_record(own, start + 72, now + 3));
    processor.ingest(&records, None);

    let profile = super::super::Profile::from_capture(processor.finish());
    let keys = profile.keys(super::super::Granularity::Function);
    let roles: Vec<(String, CodeRole)> = (0..u32::try_from(keys.count()).expect("keys"))
        .filter(|&key| keys.name(key).starts_with("JS:"))
        .map(|key| (keys.name(key), keys.role(key)))
        .collect();
    assert_eq!(
        roles,
        [("JS:^spin busy.js:1:1".to_owned(), CodeRole::Interpreter)]
    );
}

/// A perf sample record of one frame at `address`.
fn sample_record(pid: u32, address: u64, time: u64) -> Vec<u8> {
    let mut body = Vec::new();
    for word in [
        1,
        address,
        u64::from(pid) | (u64::from(pid) << 32),
        time,
        3,
        1_000,
        1,
    ] {
        body.extend_from_slice(&word.to_le_bytes());
    }
    for word in [address, 0, 0] {
        body.extend_from_slice(&word.to_le_bytes());
    }
    let mut record = 9_u32.to_le_bytes().to_vec();
    record.extend_from_slice(&0_u16.to_le_bytes());
    record.extend_from_slice(&u16::try_from(8 + body.len()).expect("small").to_le_bytes());
    record.extend_from_slice(&body);
    record
}

fn mmap_record(pid: u32, mapped: &perf::Mapped, time: u64) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&pid.to_le_bytes());
    body.extend_from_slice(&pid.to_le_bytes());
    for word in [mapped.start, mapped.end - mapped.start, mapped.file_offset] {
        body.extend_from_slice(&word.to_le_bytes());
    }
    body.extend_from_slice(&[0; 8]);
    body.extend_from_slice(&mapped.inode.to_le_bytes());
    body.extend_from_slice(&[0; 8]);
    body.extend_from_slice(&5_u32.to_le_bytes());
    body.extend_from_slice(&2_u32.to_le_bytes());
    body.extend_from_slice(&mapped.path);
    body.resize(body.len().next_multiple_of(8) + 8, 0);
    for word in [u64::from(pid) | (u64::from(pid) << 32), time, 3, 1] {
        body.extend_from_slice(&word.to_le_bytes());
    }
    let mut record = 10_u32.to_le_bytes().to_vec();
    record.extend_from_slice(&0_u16.to_le_bytes());
    record.extend_from_slice(&u16::try_from(8 + body.len()).expect("small").to_le_bytes());
    record.extend_from_slice(&body);
    record
}

#[cfg(target_os = "linux")]
#[test]
fn a_live_read_finds_code_mapped_before_it_whatever_the_drain_held_back() {
    const MS: u64 = 1_000_000;
    let own = std::process::id();
    let pid = Pid::new(own);
    let files: Vec<perf::Mapped> = perf::mappings(own)
        .expect("this process's mappings")
        .into_iter()
        .filter(|mapped| {
            mapped.executable
                && mapped.path.starts_with(b"/")
                && mapped.path.windows(3).any(|part| part == b".so")
        })
        .take(2)
        .collect();
    let [first, second] = files.as_slice() else {
        panic!("two executable file mappings: {files:?}");
    };
    let covers = |code: &[super::super::tasks::MappedCode], mapped: &perf::Mapped| {
        code.iter()
            .any(|piece| (piece.start..piece.end).contains(&mapped.start))
    };

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.ingest(&mmap_record(own, first, 1_010 * MS), Some(1_000 * MS));
    assert!(
        !covers(&processor.mapped_code(pid), first),
        "the drain processed a record past its watermark"
    );

    let mut drained = 0;
    let code = processor.code_for_read(pid, || 1_001 * MS, |_| drained += 1);
    assert_eq!(drained, 0, "drained though nothing lagged");
    assert!(!covers(&code, first), "{code:?}");

    let code = processor.code_for_read(pid, || 1_050 * MS, |_| drained += 1);
    assert_eq!(drained, 1);
    assert!(covers(&code, first), "held back: {code:?}");

    let mut rings = mmap_record(own, second, 1_060 * MS);
    let code = processor.code_for_read(
        pid,
        || 1_100 * MS,
        |blocks| {
            blocks
                .filled
                .push(crate::target::sample_event::SampleBlock::PerfBytes(
                    std::mem::take(&mut rings),
                ));
        },
    );
    assert!(covers(&code, second), "drained: {code:?}");

    let now = std::cell::Cell::new(2_000 * MS);
    let mut drained = 0;
    processor.code_for_read(
        pid,
        || {
            now.set(now.get() + 100 * MS);
            now.get()
        },
        |_| drained += 1,
    );
    assert_eq!(drained, READ_DRAINS);
}

impl Processor {
    fn ingest_after_probes(&mut self, batch: &[u8], watermark: u64) {
        let mut batch = batch.to_vec();
        self.ingest_drained_after_probes(
            |blocks| {
                blocks
                    .filled
                    .push(crate::target::sample_event::SampleBlock::PerfBytes(
                        std::mem::take(&mut batch),
                    ));
            },
            watermark,
        );
    }
}

#[test]
fn a_drain_finds_probes_then_stops_at_a_module_to_load() {
    use std::io::{BufRead as _, Write as _};
    const MS: u64 = 1_000_000;

    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/probes")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let mut child = std::process::Command::new(&program)
        .arg("defines")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the program");
    let pid = Pid::new(child.id());
    let mut names = child.stdin.take().expect("its input");
    let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
    writeln!(names, "ready").expect("name a site");
    lines.next().expect("a site").expect("its line");

    let code: Vec<perf::Mapped> = perf::mappings(pid.get())
        .expect("its mappings")
        .into_iter()
        .filter(|mapped| mapped.executable && mapped.path.starts_with(b"/"))
        .collect();
    let library = code
        .iter()
        .find(|mapped| mapped.path.windows(3).any(|part| part == b".so"))
        .expect("a library");
    let own = code
        .iter()
        .find(|mapped| mapped.path == program.as_os_str().as_encoded_bytes())
        .expect("the program's code");

    let mut batch = mmap_record(pid.get(), library, 1_000 * MS);
    batch.extend(mmap_record(pid.get(), own, 1_001 * MS));
    batch.extend(bare_sample(1_002 * MS));
    let mapped = |processor: &Processor| {
        let code = processor.mapped_code(pid);
        [library, own].map(|mapped| {
            code.iter()
                .any(|piece| (piece.start..piece.end).contains(&mapped.start))
        })
    };

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.ingest_after_probes(&batch, 2_000 * MS);
    let found = processor.found_probes(pid).found;
    assert_eq!(
        found
            .iter()
            .map(|found| std::path::Path::new(&*found.path))
            .collect::<Vec<_>>(),
        [program.as_path()]
    );
    assert_eq!(mapped(&processor), [false, false]);
    assert!(processor.images_pending() && processor.stopped_at_load());
    assert_eq!(processor.stats.processed, 1_000 * MS - 1);
    assert_eq!(processor.reorder.processed_to, 1_000 * MS - 1);
    assert!(processor.snapshot().samples.is_empty());

    processor.load_stopped();
    assert!(processor.images_pending());
    processor.ingest_after_probes(&[], 2_000 * MS);
    assert_eq!(mapped(&processor), [true, false]);
    assert!(processor.stopped_at_load());
    assert_eq!(processor.stats.processed, 1_001 * MS - 1);

    processor.load_stopped();
    assert!(!processor.images_pending());
    processor.ingest_after_probes(&[], 2_000 * MS);
    assert_eq!(mapped(&processor), [true, true]);
    assert!(!processor.stopped_at_load());
    assert_eq!(processor.stats.processed, 2_000 * MS);
    assert_eq!(processor.snapshot().samples.len(), 1);
    assert!(processor.found_probes(pid).found.is_empty(), "found twice");

    let mut at_once = Processor::new(DebugFileSearch::default(), 64);
    at_once.ingest(&batch, Some(2_000 * MS));
    assert_eq!(mapped(&at_once), [true, true]);
    assert!(!at_once.images_pending() && !at_once.stopped_at_load());
    assert_eq!(at_once.found_probes(pid).found.len(), 1);
    assert_eq!(at_once.snapshot().samples.len(), 1);

    drop(names);
    child.wait().expect("its exit");
}

#[test]
fn a_drain_finds_no_probes_ahead_of_an_exec() {
    const MS: u64 = 1_000_000;
    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/probes")
        .canonicalize()
        .expect("run `just build-test-programs`");
    let mut child = std::process::Command::new(&program)
        .arg("defines")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the program");
    let pid = Pid::new(child.id());
    let mut names = child.stdin.take().expect("its input");
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(
        child.stdout.take().expect("its output"),
    ));
    std::io::Write::write_all(&mut names, b"ready\n").expect("name a site");
    lines.next().expect("a site").expect("its line");
    let code: Vec<perf::Mapped> = perf::mappings(pid.get())
        .expect("its mappings")
        .into_iter()
        .filter(|mapped| mapped.executable && mapped.path.starts_with(b"/"))
        .collect();
    let library = code
        .iter()
        .find(|mapped| mapped.path.windows(3).any(|part| part == b".so"))
        .expect("a library");
    let own = code
        .iter()
        .find(|mapped| mapped.path == program.as_os_str().as_encoded_bytes())
        .expect("the program's code");

    let mut exec = vec![0; 64];
    exec[..4].copy_from_slice(&3_u32.to_le_bytes());
    exec[4..6].copy_from_slice(&0x2000_u16.to_le_bytes());
    exec[6..8].copy_from_slice(&64_u16.to_le_bytes());
    exec[8..12].copy_from_slice(&pid.get().to_le_bytes());
    exec[12..16].copy_from_slice(&pid.get().to_le_bytes());
    exec[16..23].copy_from_slice(b"probes\0");
    exec[40..48].copy_from_slice(&(1_001 * MS).to_le_bytes());

    let mut batch = mmap_record(pid.get(), library, 1_000 * MS);
    batch.extend(exec);
    batch.extend(mmap_record(pid.get(), own, 1_002 * MS));
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.ingest_after_probes(&batch, 2_000 * MS);
    let ahead = processor.found_probes(pid);

    while processor.stopped_at_load() {
        processor.load_stopped();
        processor.ingest_after_probes(&[], 2_000 * MS);
    }
    let after = processor.found_probes(pid);

    drop(names);
    child.wait().expect("its exit");
    assert!(ahead.found.is_empty() && !ahead.executed, "{ahead:?}");
    assert!(after.executed && after.skipped.is_empty(), "{after:?}");
    assert_eq!(after.found.len(), 1, "{after:?}");
}

fn recorded_stacks() -> Vec<u8> {
    let source = perf::Source::Clock {
        period: std::time::Duration::from_millis(1),
    };
    recorded("profile-stacks-gcc-o2-nofp", &["30000000"], source)
}

fn recorded(fixture: &str, arguments: &[&str], source: perf::Source) -> Vec<u8> {
    let options = perf::EventOptions {
        source,
        extra_sources: Vec::new(),
        stack_bytes: 16 * 1024,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 256,
        switches: false,
    };
    let mut command = std::process::Command::new(test_program(fixture));
    command.args(arguments);
    let perf::Launched {
        events, exit, gate, ..
    } = perf::launch(
        command,
        &options,
        &perf::LaunchOptions::default(),
        |_, _| Ok(()),
    )
    .expect("launch the program");

    let status = events
        .read_while(|| {
            gate.open().expect("open the gate");
            exit.join()
        })
        .expect("the launch thread ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");

    let mut blocks = perf::Blocks::default();
    events.drain_blocks(&mut blocks);
    let mut records = Vec::new();
    for block in blocks.filled {
        if let crate::target::sample_event::SampleBlock::PerfBytes(bytes) = block {
            records.extend_from_slice(&bytes);
        }
    }
    records
}

fn test_program(fixture: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs")
        .join(fixture)
}

/// The fixture's unnamed leaf, found by decoding the call in
/// `described_caller`, and the address of each of its instructions.
fn undescribed_leaf(program: &std::path::Path) -> (u64, Vec<u64>) {
    use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

    let data = std::fs::read(program).expect("read the fixture");
    let file = object::File::parse(data.as_slice()).expect("parse the fixture");
    let text = file.section_by_name(".text").expect("a .text section");
    let code = text.data().expect("the text's bytes");
    let decode = |address: u64| {
        let offset = usize::try_from(address - text.address()).expect("an offset");
        iced_x86::Decoder::with_ip(64, &code[offset..], address, iced_x86::DecoderOptions::NONE)
    };

    let caller = file
        .symbols()
        .find(|symbol| symbol.name() == Ok("described_caller"))
        .expect("described_caller");
    let leaf = decode(caller.address())
        .into_iter()
        .take_while(|instruction| instruction.ip() < caller.address() + caller.size())
        .find(|instruction| instruction.mnemonic() == iced_x86::Mnemonic::Call)
        .expect("described_caller calls the leaf")
        .near_branch_target();
    assert!(
        file.symbols().all(|symbol| symbol.address() != leaf),
        "the leaf has no symbol"
    );

    let mut instructions = Vec::new();
    for instruction in decode(leaf) {
        instructions.push(instruction.ip());
        if instruction.mnemonic() == iced_x86::Mnemonic::Ret {
            break;
        }
    }
    (leaf, instructions)
}

/// Samples undescribed code at every instruction, through a real perf
/// breakpoint that takes one sample each time the instruction runs, so the
/// test needs no clock and no particular vDSO.
#[test]
fn a_stack_in_code_with_no_symbol_or_unwind_information_goes_on_to_its_callers() {
    let program = test_program("profile-undescribed");
    let (leaf, instructions) = undescribed_leaf(&program);
    assert_eq!(instructions.len(), 6, "push, mov, lea, imul, pop, ret");
    let expected = format!("<unnamed profile-undescribed+{leaf:#x}>");

    for address in instructions {
        let source = perf::Source::Breakpoint { address, period: 1 };
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.ingest(&recorded("profile-undescribed", &[], source), None);
        let stacks = super::super::Profile::from_capture(processor.finish()).stacks();

        let context = format!("at {address:#x}: {stacks:#?}");
        assert_eq!(stacks.len(), 1, "the leaf runs once; {context}");
        let stack = &stacks[0];
        assert_eq!(
            stack.ending,
            super::super::StackEnding::Complete,
            "{context}"
        );
        assert_eq!(
            stack.functions,
            [
                expected.as_str(),
                "described_caller",
                "main",
                "__libc_start_call_main",
                "__libc_start_main",
                "_start",
            ],
            "{context}"
        );
    }
}

#[test]
fn a_stack_the_kernel_could_not_read_whole_is_not_called_exhausted() {
    let mut records = recorded_stacks();
    let mut at = 0;
    while let Some(Ok((record, length))) = decode::next(&records[at..]) {
        if let decode::Record::Sample(sample) = record
            && sample.stack.len() > 64
        {
            let used = sample.stack.as_ptr().addr() - records.as_ptr().addr()
                + usize::try_from(sample.stack_asked).unwrap();
            records[used..used + 8].copy_from_slice(&64_u64.to_le_bytes());
        }
        at += length;
    }

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.copies_stacks_of(16 * 1024);
    processor.ingest(&records, None);
    let capture = processor.finish();
    let truncated = |why: Truncation| capture.account(AccountKind::Truncated as u32 + why as u32);
    assert!(truncated(Truncation::Unreadable) > 0);
    assert_eq!(truncated(Truncation::StackCopyExhausted), 0);
}

#[test]
fn only_a_copy_the_reader_cut_is_called_shortened() {
    use crate::unwind::sample::StackEnd;

    let bytes = vec![0; 65_528];
    let ended = |asked: usize, copied: usize, configured: u64| {
        let stack = super::moment::Stack {
            bytes: &bytes[..copied],
            asked: asked as u64,
        };
        let end = StackEnd::Truncated(Truncation::StackCopyExhausted, None);
        match super::state::classify_stack_end(end, stack, configured) {
            StackEnd::Truncated(reason, _) => reason,
            StackEnd::Complete => panic!("a cut stack is not complete"),
        }
    };

    assert_eq!(ended(512, 512, 65_528), Truncation::StackShortened);
    // The kernel trims a copy to what fits in a record.
    assert_eq!(
        ended(65_000, 65_000, 65_528),
        Truncation::StackCopyExhausted
    );
    assert_eq!(ended(65_000, 64, 65_528), Truncation::Unreadable);
    assert_eq!(
        ended(65_528, 65_528, 65_528),
        Truncation::StackCopyExhausted
    );
    assert_eq!(ended(512, 512, 512), Truncation::StackCopyExhausted);
}

#[test]
fn a_sample_the_kernel_copied_no_stack_for_is_not_called_shortened() {
    let recorded = recorded_stacks();
    let mut records = Vec::new();
    let mut at = 0;
    while let Some(Ok((record, length))) = decode::next(&recorded[at..]) {
        let start = records.len();
        records.extend_from_slice(&recorded[at..at + length]);
        if let decode::Record::Sample(sample) = record
            && sample.stack_asked > 0
        {
            // A copy of no bytes is a size of zero, with neither bytes nor a count after it.
            let stack = start + sample.stack.as_ptr().addr() - recorded[at..].as_ptr().addr();
            let asked = usize::try_from(sample.stack_asked).unwrap();
            records.drain(stack..stack + asked + 8);
            records[stack - 8..stack].fill(0);
            let length = u16::try_from(records.len() - start).unwrap();
            records[start + 6..start + 8].copy_from_slice(&length.to_le_bytes());
        }
        at += length;
    }

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.copies_stacks_of(16 * 1024);
    processor.ingest(&records, None);
    let capture = processor.finish();
    let truncated = |why: Truncation| capture.account(AccountKind::Truncated as u32 + why as u32);
    assert!(truncated(Truncation::NoStack) > 0);
    assert_eq!(truncated(Truncation::StackShortened), 0);
}

#[test]
fn a_sample_allocates_nothing_once_its_stack_was_seen() {
    const ROUNDS: usize = 4;
    let records = recorded_stacks();
    let (mut samples, mut times) = (Vec::new(), Vec::new());
    let mut rest = records.as_slice();
    while let Some(Ok((record, length))) = decode::next(rest) {
        if let decode::Record::Sample(sample) = record {
            samples.extend_from_slice(&rest[..length]);
            times.push(sample.time);
        }
        rest = &rest[length..];
    }
    assert!(times.len() > 50, "{} samples", times.len());

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.ingest(&records, None);
    let middle = times[times.len() / 2];
    let replay = |processor: &mut Processor| {
        processor.ingest(&samples, Some(middle));
        processor.ingest(&[], None);
    };
    replay(&mut processor);

    let before = crate::timings::alloc::thread_allocated();
    for _ in 0..ROUNDS {
        replay(&mut processor);
    }
    let allocated = crate::timings::alloc::thread_allocated().since(&before);
    let capture = processor.finish();
    assert_eq!(capture.samples.len(), (ROUNDS + 2) * times.len());
    assert!(
        allocated.blocks <= 4,
        "{allocated:?} over {} samples",
        ROUNDS * times.len()
    );
}

fn perf_record(identifier: u64, time: u64, rest: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();

    for word in [identifier, 7 | (8 << 32), time, 3] {
        body.extend_from_slice(&word.to_le_bytes());
    }

    body.extend_from_slice(rest);
    let mut record = 9_u32.to_le_bytes().to_vec();
    record.extend_from_slice(&0_u16.to_le_bytes());
    record.extend_from_slice(&u16::try_from(8 + body.len()).expect("small").to_le_bytes());
    record.extend_from_slice(&body);
    record
}

/// Adds a sample's instruction, which an output event's record lacks.
fn with_instruction(mut record: Vec<u8>, instruction: u64) -> Vec<u8> {
    record.splice(16..16, instruction.to_le_bytes());
    let length = u16::try_from(record.len()).expect("small");
    record[6..8].copy_from_slice(&length.to_le_bytes());
    record
}

fn bare_sample(time: u64) -> Vec<u8> {
    let mut rest = Vec::new();

    for word in [1_000_u64, 0, 0, 0] {
        rest.extend_from_slice(&word.to_le_bytes());
    }

    with_instruction(perf_record(1, time, &rest), 0)
}

fn frames_record(time: u64, holds: bool, task: u64) -> Vec<u8> {
    let mut stack = Vec::new();

    for word in [9_u32, 40, 8, 7] {
        stack.extend_from_slice(&word.to_le_bytes());
    }

    stack.extend_from_slice(&0_u64.to_le_bytes());
    stack.extend_from_slice(&task.to_le_bytes());
    stack.extend_from_slice(&0_u32.to_le_bytes());
    stack.extend_from_slice(&[4, if holds { 1 } else { 3 }, 0, 0]);

    let mut rest = u32::try_from(stack.len() + 4)
        .expect("small")
        .to_le_bytes()
        .to_vec();
    rest.extend_from_slice(&stack);
    rest.extend_from_slice(&[0; 4]);
    perf_record(42, time, &rest)
}

fn gil_spans(capture: &Capture) -> Vec<(i64, i64)> {
    let mut spans: Vec<(i64, i64)> = capture
        .zones
        .iter()
        .map(|zone| (zone.start, zone.end))
        .collect();
    spans.sort_unstable();
    spans
}

#[test]
fn each_record_of_python_frames_goes_with_the_next_sample_of_its_thread() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.interpret(vec![42]);

    let mut batch = frames_record(10_500, true, 0);
    batch.extend(bare_sample(10_000));
    processor.ingest(&batch, Some(50_000_000));

    processor.ingest(&frames_record(100_000_000, true, 0), Some(95_000_000));
    processor.ingest(&bare_sample(100_000_000), Some(150_000_000));

    let mut batch = frames_record(200_000_000, true, 0);
    batch.extend(bare_sample(200_000_000));
    processor.ingest(&batch, Some(199_000_000));
    processor.ingest(&[], Some(250_000_000));

    processor.ingest(&frames_record(300_000_000, true, 0), Some(301_000_000));
    processor.ingest(&[], Some(400_000_000));
    processor.ingest(&bare_sample(400_000_000), Some(450_000_000));

    let capture = processor.finish();
    assert_eq!(
        gil_spans(&capture),
        [
            (9_000, 10_000),
            (99_999_000, 100_000_000),
            (199_999_000, 200_000_000),
        ]
    );
}

#[test]
fn a_sample_is_claimed_for_the_asyncio_task_its_record_names() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.interpret(vec![42]);
    let located = |object| Snapshot {
        located: vec![crate::profiler::tasks::Located {
            object,
            noun: "task",
            number: object,
            labels: None,
        }],
        ..Snapshot::default()
    };

    let pid = Pid::new(7);
    processor.task_snapshot(pid, (1_000, 2_000), 0, &located(0x5000));
    let mut batch = frames_record(10_000, false, 0x5000);
    batch.extend(bare_sample(10_000));
    batch.extend(frames_record(11_000, false, 0x6000));
    batch.extend(bare_sample(11_000));
    processor.ingest(&batch, Some(50_000));
    processor.task_snapshot(pid, (60_000, 61_000), 0, &located(0x5000));
    let capture = processor.finish();
    assert_eq!(capture.account(AccountKind::TaskSamples as u32), 1);
}

#[test]
fn samples_stand_for_the_samples_their_period_dropped_once_per_capture() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.shared(0, 1_000, 10, 0);
    processor.shared(1_000, 2_000, 400, 100);
    processor.shared(2_000, 3_000, 50, 50);
    processor.shared(3_000, 4_000, 30, 7);
    processor.shared(4_000, 5_000, 20, 0);

    let builder = processor.builder();
    let thread = builder.thread(Pid::new(7), Tid::new(7), 0);
    for time in [500, 1_500, 2_500, 3_500, 6_000] {
        builder.sample(thread, time, 70, NONE, NONE);
    }

    let weights = |capture: &crate::capture::Capture| {
        capture
            .samples
            .iter()
            .map(|sample| (sample.time, sample.weight))
            .collect::<Vec<_>>()
    };
    let expected = [
        (500, 287),
        (1_500, 287),
        (2_500, 70),
        (3_500, 500),
        (6_000, 70),
    ];
    assert_eq!(weights(&processor.snapshot()), expected);
    assert_eq!(weights(&processor.snapshot()), expected);
    let capture = processor.finish();
    assert_eq!(weights(&capture), expected);
    assert_eq!(capture.account(AccountKind::RaisedSamples as u32), 510);
    assert_eq!(capture.account(AccountKind::KeptSamples as u32), 157);
}

#[test]
fn samples_add_up_to_the_cpu_time_the_events_counted() {
    let recorded = |weight: Option<&str>, kernel_stacks: bool| {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.set_kernel_stacks(kernel_stacks);
        let builder = processor.builder();
        if let Some(weight) = weight {
            builder.setting("weight", weight);
        }
        let (first, second) = (
            builder.thread(Pid::new(7), Tid::new(7), 0),
            builder.thread(Pid::new(7), Tid::new(8), 0),
        );
        builder.sample(first, 100, 30, NONE, NONE);
        builder.sample(first, 200, 70, NONE, NONE);
        builder.sample(second, 300, 100, NONE, NONE);
        processor.observe(
            1_000,
            perf::Counts {
                counted: 500,
                ..perf::Counts::default()
            },
        );
        processor
    };
    let weights = |capture: &crate::capture::Capture| capture.samples.weight.clone();

    let mut processor = recorded(None, true);
    assert_eq!(weights(&processor.snapshot()), [75, 175, 250]);
    let capture = processor.finish();
    assert_eq!(weights(&capture), [75, 175, 250]);
    assert_eq!(capture.account(AccountKind::SampledCpu as u32), 200);

    let capture = recorded(None, false).finish();
    assert_eq!(weights(&capture), [30, 70, 300, 100]);
    assert_eq!(capture.account(AccountKind::SampledCpu as u32), 200);

    let capture = recorded(Some("executions"), true).finish();
    assert_eq!(weights(&capture), [30, 70, 100]);
    assert_eq!(capture.account(AccountKind::SampledCpu as u32), 0);
}

#[test]
fn an_event_without_a_counter_for_part_of_the_run_is_scaled_to_all_of_it() {
    const FIRST: u32 = 0;
    const SECOND: u32 = 1;
    const TAGGED_BY_FIRST: u32 = 2;

    let recorded = |program_ran, events_ran: [u64; 2]| {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.set_tagged_stream(FIRST, TAGGED_BY_FIRST);
        let builder = processor.builder();
        let thread = builder.thread(Pid::new(7), Tid::new(7), 0);
        for event in [FIRST, SECOND, TAGGED_BY_FIRST] {
            builder.sample_with_event(thread, 100, 70, NONE, NONE, event);
        }
        processor.observe(
            1_000,
            perf::Counts {
                program_ran,
                events_ran: events_ran.to_vec(),
                ..perf::Counts::default()
            },
        );

        let once = processor.snapshot().samples.weight;
        let capture = processor.finish();
        assert_eq!(capture.samples.weight, once);
        let shares = [FIRST, SECOND].map(|event| {
            capture
                .setting(&super::super::sampled_share(event))
                .map(str::to_owned)
        });
        (once, shares)
    };

    let share = |percent: &str| Some(percent.to_owned());
    assert_eq!(
        recorded(1_000, [700, 1_000]),
        (vec![100, 70, 100], [share("70"), None])
    );
    assert_eq!(
        recorded(1_000, [700, 500]),
        (vec![100, 140, 100], [share("70"), share("50")])
    );

    assert_eq!(
        recorded(1_000, [950, 0]),
        (vec![70, 70, 70], [None, share("0")]),
        "never had a counter"
    );
    assert_eq!(
        recorded(0, [700, 500]),
        (vec![70, 70, 70], [None, None]),
        "paused"
    );
}

#[test]
fn a_clock_beside_a_precise_event_does_not_count_as_inexact() {
    const EXACT_IP: u16 = 1 << 14;
    let precise = |identifier: u64, time, misc: u16| {
        let mut record = bare_sample(time);
        record[4..6].copy_from_slice(&misc.to_le_bytes());
        record[8..16].copy_from_slice(&identifier.to_le_bytes());
        record
    };

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.register_event_ids(&[(2, 1)]);
    for (time, identifier, misc) in [(10, 1, 0), (20, 1, 0), (30, 2, EXACT_IP), (40, 2, 0)] {
        processor.ingest(&precise(identifier, time, misc), None);
    }
    assert_eq!(processor.finish().setting("exact ip samples"), Some("1/2"));
}

#[test]
fn parallel_sample_run_matches_sequential_ingestion() {
    const COUNT: u64 = 40;
    let mut batched = Processor::new(DebugFileSearch::default(), 64);
    let mut batch = Vec::new();
    for i in 0..COUNT {
        batch.extend(bare_sample(10_000 + i * 1_000));
    }
    batched.ingest(&batch, Some(100_000));
    assert_eq!(batched.samples_recorded(), COUNT);

    let mut sequential = Processor::new(DebugFileSearch::default(), 64);
    for i in 0..COUNT {
        let one = bare_sample(10_000 + i * 1_000);
        sequential.ingest(&one, Some(100_000));
    }
    assert_eq!(sequential.samples_recorded(), COUNT);

    let par = batched.finish();
    let seq = sequential.finish();
    assert_eq!(par.samples.len(), seq.samples.len());
    assert_eq!(par.samples.len(), usize::try_from(COUNT).unwrap());
    let par_pairs: Vec<_> = par
        .samples
        .iter()
        .map(|s| (s.time, s.weight, s.stack))
        .collect();
    let seq_pairs: Vec<_> = seq
        .samples
        .iter()
        .map(|s| (s.time, s.weight, s.stack))
        .collect();
    assert_eq!(par_pairs, seq_pairs);
}

#[cfg(target_os = "linux")]
#[test]
fn mapped_executable_paths_discovers_shared_libraries_for_self() {
    let pid = std::process::id();
    let paths = mapped_executable_paths(pid);
    assert!(
        paths.iter().any(|path| path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(".so"))),
        "expected at least one mapped shared library in /proc/{pid}/maps, got {paths:?}"
    );

    // Spawn a tiny dynamically linked child parked on stdin so we test
    // `call_sites_for_process(..., Some(child_pid))` without scanning the
    // multi-hundred-MB debug test binary.
    let probe_bin = std::path::Path::new("/bin/sh");
    if probe_bin.exists()
        && let Ok(mut child) = std::process::Command::new(probe_bin)
            .args(["-c", "read _"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    {
        let child_pid = child.id();
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let _ = processor.call_sites_for_process(probe_bin, None);
        let _ = processor.call_sites_for_process(probe_bin, Some(child_pid));
        drop(child.stdin.take());
        let _ = child.wait();
    }
}

#[test]
fn nested_and_generic_lambdas_attach_to_named_enclosing_scope() {
    assert!(is_anonymous_callable("operator()"));
    assert!(is_anonymous_callable(
        "operator()<(lambda at highway_inflate.cpp:1104:36)>"
    ));
    assert!(is_anonymous_callable("{closure#0}"));
    assert!(!is_anonymous_callable("Write<true>"));
    assert!(!is_anonymous_callable("Write<true>::operator()"));

    assert_eq!(
        qualify_anonymous_callable(
            Arc::from("operator()<(lambda at highway_inflate.cpp:1104:36)>"),
            Some("Write<true>"),
            Some(("highway_inflate.cpp".to_owned(), 1104)),
        )
        .as_ref(),
        "Write<true>::operator()<(lambda at highway_inflate.cpp:1104:36)>"
    );

    assert_eq!(
        qualify_anonymous_callable(
            Arc::from("operator()"),
            Some("Write<true>::operator()<(lambda at highway_inflate.cpp:1104:36)>::operator()"),
            None,
        )
        .as_ref(),
        "Write<true>::operator()"
    );

    assert_eq!(
        qualify_anonymous_callable(
            Arc::from("operator()"),
            Some("WTF::ScopedLambda::__invoke::operator()"),
            None,
        )
        .as_ref(),
        "WTF::ScopedLambda::__invoke::operator()"
    );

    assert_eq!(
        qualify_anonymous_callable(
            Arc::from("operator()"),
            Some("A::operator()<B>::C::foo<int>"),
            None,
        )
        .as_ref(),
        "A::operator()<B>::C::foo<int>::operator()"
    );

    assert_eq!(
        qualify_anonymous_callable(
            Arc::from("operator()"),
            Some("operator()"),
            Some(("src/inflate.cpp".to_owned(), 42)),
        )
        .as_ref(),
        "operator()@inflate.cpp:42"
    );
}

#[test]
fn exited_v8_process_maps_its_builtin_copy_instead_of_generated_code() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let id = ModuleImageId::new(0);
    let bounds = crate::AddressRange {
        start: ImageAddress::new(0),
        end: ImageAddress::new(0x40_0000),
    };
    let info =
        crate::debug_info::runtime_code::load(std::path::Path::new("/fake/node"), id, bounds)
            .expect("synthetic image");
    let module = processor
        .sink
        .builder
        .module("/fake/node", None, [1; 16], 0x40_0000);
    processor.modules.images.push(Image {
        v8: true,
        info: Some(info),
        id,
        module,
        probes: None,
        copied: Some((ImageAddress::new(0x10_0000), ImageAddress::new(0x30_4d78))),
        code_keepers: std::sync::OnceLock::new(),
        anonymous: false,
        deferred: None,
        generated: false,
        pending: None,
    });

    let pid = Pid::new(u32::MAX);
    processor
        .modules
        .processes
        .entry(pid)
        .or_default()
        .mapped
        .edit()
        .push(Mapped {
            start: 0x5555_5555_4000,
            end: 0x5555_5595_4000,
            image: 0,
            loaded: LoadedModule {
                id: ModuleId::new(1),
                image: id,
                load_bias: LoadBias::new(0x5555_5555_4000),
                window: None,
            },
        });

    // Exact page-rounded length (`0x20_5000`) of `0x30_4d78 - 0x10_0000 == 0x20_4d78`
    // resolves to the V8 image's builtin window even after `/proc/<pid>` is gone.
    processor.v8_code(pid, 2_000, 0x7f00_0000_0000..0x7f00_0020_5000, true);
    assert_eq!(
        code_at(
            &processor.modules.processes,
            &processor.modules.images,
            pid,
            0x7f00_0000_1234
        ),
        Some(interpreted::CodeAt::Runtime(ImageAddress::new(0x10_1234)))
    );

    // Both the main isolate and a `worker_threads` worker isolate allocate their own
    // `0x20_5000` builtin remap; distinct JIT code pages (`0x4_0000`) stay generated.
    processor.v8_code(pid, 3_000, 0x7f00_1000_0000..0x7f00_1004_0000, true);
    assert_eq!(
        code_at(
            &processor.modules.processes,
            &processor.modules.images,
            pid,
            0x7f00_1000_0100
        ),
        Some(interpreted::CodeAt::Generated)
    );
    processor.v8_code(pid, 4_000, 0x7f00_2000_0000..0x7f00_2020_5000, true);
    assert_eq!(
        code_at(
            &processor.modules.processes,
            &processor.modules.images,
            pid,
            0x7f00_2000_1234
        ),
        Some(interpreted::CodeAt::Runtime(ImageAddress::new(0x10_1234)))
    );
}

#[test]
fn label_period_ns_sizes_gil_zones_independently_of_hardware_sample_period() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.interpret(vec![42]);
    // 1 kHz hardware event (`cycles`): each sample spans 1 ms even when
    // `sample.period` is 25,000,000 hardware cycles.
    processor.set_label_period_ns(Some(1_000_000));

    let mut sample_rest = Vec::new();
    for word in [25_000_000_u64, 0, 0, 0] {
        sample_rest.extend_from_slice(&word.to_le_bytes());
    }
    let mut batch = frames_record(100_000_000, true, 0);
    batch.extend(with_instruction(
        perf_record(1, 100_000_000, &sample_rest),
        0,
    ));
    processor.ingest(&batch, None);

    let capture = processor.finish();
    assert_eq!(capture.zones.start.len(), 1);
    assert_eq!(capture.zones.start[0], 99_000_000);
    assert_eq!(capture.zones.end[0], 100_000_000);
}

#[test]
fn exec_comm_does_not_drop_post_exec_early_python_naming() {
    use object::{Object as _, ObjectSegment as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.interpret(vec![42]);
    let pid = Pid::new(77);

    let Some(cpython) = std::env::var_os("MICROSCOPE_CPYTHON") else {
        return;
    };
    let lib_dir = std::path::PathBuf::from(cpython).join("3.12");
    let python = std::fs::canonicalize(lib_dir.join("python")).expect("python 3.12");
    let lib = python
        .parent()
        .and_then(|bin| bin.parent())
        .map(|root| root.join("lib/libpython3.12.so.1.0"))
        .expect("libpython 3.12");
    let Ok(meta) = std::fs::metadata(&lib) else {
        return;
    };
    let bytes = std::fs::read(&lib).expect("read libpython");
    let elf = object::File::parse(bytes.as_slice()).expect("parse libpython");
    let text_offset = elf
        .segments()
        .find(
            |seg| matches!(seg.flags(), object::SegmentFlags::Elf { p_flags } if p_flags & 1 != 0),
        )
        .expect("executable segment")
        .file_range()
        .0;

    // Post-exec Mmap is observed early (during `drain_while_loading`) at t = 1_500.
    let path_bytes = lib.as_os_str().as_bytes();
    processor.mapped_early(&decode::Mmap {
        pid,
        start: 0x7f00_0000_0000 + text_offset,
        length: meta.len().saturating_sub(text_offset),
        file_offset: text_offset,
        inode: Some(meta.ino()),
        executable: true,
        path: path_bytes,
        time: 1_500,
    });
    assert!(
        processor
            .probes
            .interpreted
            .as_ref()
            .is_some_and(|interp| interp.has_runtime(pid)),
        "early_python should be active after post-exec mmap"
    );

    // Later, `Comm { exec: true }` at t = 1_000 (< 1_500) crosses the watermark.
    processor.process(decode::Record::Comm {
        pid,
        tid: Tid::new(77),
        name: b"python3.12",
        exec: true,
        time: 1_000,
    });
    assert!(
        processor
            .probes
            .interpreted
            .as_ref()
            .is_some_and(|interp| interp.has_runtime(pid)),
        "post-exec early_python naming must survive Comm {{ exec: true }} from earlier timestamp"
    );

    // Exiting the process must clear early_python.
    processor.exited(pid);
    assert!(
        processor
            .probes
            .interpreted
            .as_ref()
            .is_some_and(|interp| !interp.has_runtime(pid)),
        "exited must clear early_python"
    );
}

#[test]
fn stored_code_cache_hits_per_process_and_clears_on_exec_and_exit() {
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let pid_a = Pid::new(1001);
    let pid_b = Pid::new(1002);
    let key_a = (0_usize, 0x10_000_u64, 0x40_000_u64, 0x80_000_u64);
    let key_b = (0_usize, 0x20_000_u64, 0x50_000_u64, 0x90_000_u64);
    let builtins_a = vec![(ImageAddress::new(0x1000), ImageAddress::new(0x3000))];
    let builtins_b = vec![(ImageAddress::new(0x4000), ImageAddress::new(0x6000))];

    let mut loads_a = 0_usize;
    {
        let state_a = processor.modules.processes.entry(pid_a).or_default();
        // Transient empty read (e.g. before V8 initializes its embedded blob)
        // must not poison the cache.
        assert!(
            image_store::cached_stored_code(&mut state_a.stored_code, key_a, || {
                loads_a += 1;
                Vec::new()
            })
            .is_empty()
        );
        assert_eq!(loads_a, 1);

        // First non-empty lookup populates the per-process cache; repeated
        // drains hit the cache without re-reading live process memory.
        for _ in 0..4 {
            let got = image_store::cached_stored_code(&mut state_a.stored_code, key_a, || {
                loads_a += 1;
                builtins_a.clone()
            });
            assert_eq!(got, builtins_a.as_slice());
        }
        assert_eq!(loads_a, 2);
    }

    // Another process sharing the same image index keeps its own cache entry
    // (never shares virtual/process-specific lookups globally on `Image`).
    let mut loads_b = 0_usize;
    {
        let state_b = processor.modules.processes.entry(pid_b).or_default();
        let got = image_store::cached_stored_code(&mut state_b.stored_code, key_b, || {
            loads_b += 1;
            builtins_b.clone()
        });
        assert_eq!(got, builtins_b.as_slice());
        assert_eq!(loads_b, 1);
    }

    // `Comm { exec: true }` invalidates only the exec'ing process's cache.
    processor.process(decode::Record::Comm {
        pid: pid_a,
        tid: pid_a.leader(),
        name: b"node",
        exec: true,
        time: 5_000,
    });
    assert!(
        processor.modules.processes[&pid_a].stored_code.is_empty(),
        "exec must clear cached stored_code for the exec'ing process"
    );
    assert_eq!(
        processor.modules.processes[&pid_b]
            .stored_code
            .get(&key_b)
            .map(Vec::as_slice),
        Some(builtins_b.as_slice()),
        "exec in one process must not disturb another process's cache"
    );

    // Next lookup after exec re-reads and re-caches.
    let state_a = processor.modules.processes.entry(pid_a).or_default();
    let refreshed = vec![(ImageAddress::new(0x7000), ImageAddress::new(0x9000))];
    let got = image_store::cached_stored_code(&mut state_a.stored_code, key_a, || {
        loads_a += 1;
        refreshed.clone()
    });
    assert_eq!(got, refreshed.as_slice());
    assert_eq!(loads_a, 3);

    // Final thread exit drops the process's state and cache completely.
    processor.process(decode::Record::Exit {
        pid: pid_a,
        tid: pid_a.leader(),
        time: 6_000,
    });
    assert!(!processor.modules.processes.contains_key(&pid_a));
}
