use super::*;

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
        bun: false,
        info: Some(info),
        id,
        module,
        probes: None,
        copied: Some((ImageAddress::new(0x10_0000), ImageAddress::new(0x30_4d78))),
        code_keepers: std::sync::OnceLock::new(),
        v8_builtins_span: std::sync::OnceLock::new(),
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
