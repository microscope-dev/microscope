use super::*;

const FOREIGN_CORE: &str = "core-foreign/crash.core";

fn foreign(update: impl FnOnce(&mut CoreDumpOptions)) -> CoreDumpOptions {
    let mut options = CoreDumpOptions::new(core(FOREIGN_CORE));
    update(&mut options);
    options
}

async fn foreign_modules() -> Vec<(PathBuf, PathBuf)> {
    let scenario = Scenario::open_core(
        "foreign modules",
        &foreign(|options| options.allow_module_mismatch = true),
    );
    let info = core_info(&scenario);
    scenario.shutdown().await;

    file_images(&info)
        .map(|module| {
            let recorded = PathBuf::clone(&module.recorded_path);
            let original = if recorded
                .parent()
                .is_some_and(|directory| directory.ends_with("core-foreign"))
            {
                match recorded.file_name().and_then(|name| name.to_str()) {
                    Some("libc.so.6") => core("libc-foreign.so.6"),
                    Some(name) => core(name),
                    None => panic!("unnamed module {}", recorded.display()),
                }
            } else {
                recorded.clone()
            };

            (recorded, original)
        })
        .collect()
}

fn named(modules: &[(PathBuf, PathBuf)], prefix: &str) -> (PathBuf, PathBuf) {
    modules
        .iter()
        .find(|(recorded, _)| {
            recorded
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(prefix))
        })
        .unwrap_or_else(|| panic!("no {prefix} module in {modules:#?}"))
        .clone()
}

fn place(root: &Path, recorded: &Path, source: &Path) -> PathBuf {
    let target = root.join(recorded.strip_prefix("/").expect("absolute recorded path"));
    fs::create_dir_all(target.parent().expect("recorded parent")).expect("create directories");
    fs::copy(source, &target).expect("copy module");
    target
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").expect("writing to a String cannot fail");
        text
    })
}

fn build_id(path: &Path) -> Vec<u8> {
    let data = fs::read(path).expect("read module");
    object::File::parse(data.as_slice())
        .expect("parse module")
        .build_id()
        .expect("read build-id")
        .expect("module has a build-id")
        .to_vec()
}

fn loaded_from(info: &CoreDumpInfo, name: &str) -> (PathBuf, ModuleIdentity) {
    info.modules
        .iter()
        .find_map(|module| match &module.state {
            CoreModuleState::Loaded {
                module: loaded,
                identity,
            } if module.recorded_path.file_name() == Some(name.as_ref()) => {
                Some((PathBuf::clone(&loaded.path), identity.clone()))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("{name} is not loaded: {info:#?}"))
}

#[tokio::test]
async fn cores_from_other_machines_load_every_module_from_a_sysroot() {
    let host = Debugger::open_core(&foreign(|_| {}));
    assert!(
        matches!(&host, Err(Error::CoreModuleMismatch { path, detail })
            if path.ends_with("core-foreign/crash-gcc-o0") && detail.contains("build-id")),
        "{:?}",
        host.err()
    );

    let modules = foreign_modules().await;
    let (interpreter, interpreter_file) = named(&modules, "ld-linux");
    let root = ScratchDir::new("foreign-sysroot");

    for (recorded, original) in modules
        .iter()
        .filter(|(recorded, _)| *recorded != interpreter)
    {
        place(root.path(), recorded, original);
    }

    let options = foreign(|options| options.sysroot = Some(root.path().to_owned()));

    let partial = Scenario::open_core("partial sysroot", &options);
    let info = core_info(&partial);
    let missing = info
        .modules
        .iter()
        .find(|module| *module.recorded_path == interpreter)
        .expect("the interpreter is recorded");
    assert_eq!(missing.state, CoreModuleState::Missing);
    assert_eq!(
        missing.build_id.as_deref(),
        Some(build_id(&interpreter_file).as_slice())
    );
    partial.shutdown().await;

    place(root.path(), &interpreter, &interpreter_file);
    let scenario = Scenario::open_core("sysroot", &options);
    let info = core_info(&scenario);
    let canonical_root = root.path().canonicalize().expect("canonical sysroot");
    assert_eq!(file_images(&info).count(), modules.len());
    for module in file_images(&info) {
        let CoreModuleState::Loaded {
            module: loaded,
            identity,
        } = &module.state
        else {
            panic!(
                "{} is not loaded: {info:#?}",
                module.recorded_path.display()
            );
        };

        assert_eq!(identity, &ModuleIdentity::BuildId);
        assert!(loaded.path.starts_with(&canonical_root), "{loaded:?}");

        assert_eq!(
            module.build_id.as_deref(),
            Some(build_id(&loaded.path).as_slice())
        );
    }

    let (_, names) = named_frames(&scenario).await;
    assert_eq!(names[0].1.as_deref(), Some("crash_segv"));
    assert_eq!(names[1].1.as_deref(), Some("main"));
    assert_eq!(names[2].0, "libc.so.6", "{names:#?}");
    assert_eq!(signed(&variable(&scenario, "depth").await), 3);

    assert_eq!(
        signed(&variable(&scenario, "crash_library_value").await),
        321
    );

    let message = scenario
        .operation(
            "message",
            scenario.handle().runtime_address("crash_message"),
        )
        .await;
    let read = scenario
        .operation("read message", scenario.handle().read_memory(message, 29))
        .await;
    assert_eq!(read.completion, MemoryReadCompletion::Complete);
    assert_eq!(&*read.bytes, b"post-mortem read-only message");

    assert_eq!(signed(&variable(&scenario, "crash_tls").await), 100);
    scenario.shutdown().await;
}

#[tokio::test]
async fn sysroot_paths_resolve_inside_the_sysroot_and_open_only_regular_files() {
    let modules = foreign_modules().await;
    let (executable, executable_file) = named(&modules, "crash-gcc-o0");
    let (library, library_file) = named(&modules, "libcrash.so");
    let (libc, _) = named(&modules, "libc.so.6");
    let root = ScratchDir::new("escaping-sysroot");
    for (recorded, original) in &modules {
        place(root.path(), recorded, original);
    }

    let decoy = |name: &str| core(name).strip_prefix("/").expect("absolute").to_owned();
    let absolute = place(root.path(), &core("libcrash-rebuilt.so"), &library_file);
    let relative = place(root.path(), &core("crash-gcc-o0-rebuilt"), &executable_file);

    let library_link = root.path().join(library.strip_prefix("/").unwrap());
    fs::remove_file(&library_link).unwrap();
    std::os::unix::fs::symlink(
        Path::new("/").join(decoy("libcrash-rebuilt.so")),
        &library_link,
    )
    .unwrap();

    let executable_link = root.path().join(executable.strip_prefix("/").unwrap());
    fs::remove_file(&executable_link).unwrap();
    let climb = "../".repeat(executable.components().count() + 4);
    std::os::unix::fs::symlink(
        Path::new(&climb).join(decoy("crash-gcc-o0-rebuilt")),
        &executable_link,
    )
    .unwrap();

    let options = foreign(|options| options.sysroot = Some(root.path().to_owned()));
    let scenario = Scenario::open_core("links in sysroot", &options);
    let info = core_info(&scenario);
    assert_eq!(
        loaded_from(&info, "crash-gcc-o0"),
        (relative.canonicalize().unwrap(), ModuleIdentity::BuildId)
    );
    assert_eq!(
        loaded_from(&info, "libcrash.so"),
        (absolute.canonicalize().unwrap(), ModuleIdentity::BuildId)
    );
    scenario.shutdown().await;

    let libc_path = root.path().join(libc.strip_prefix("/").unwrap());
    fs::remove_file(&libc_path).unwrap();
    nix::unistd::mkfifo(&libc_path, nix::sys::stat::Mode::S_IRWXU).expect("create FIFO");

    let fifo = Debugger::open_core(&options);
    assert!(
        matches!(&fifo, Err(Error::CoreModuleRead { path, error })
            if path.ends_with("core-foreign/libc.so.6")
                && error.kind() == std::io::ErrorKind::InvalidInput),
        "{:?}",
        fifo.err()
    );

    let not_directory = foreign(|options| options.sysroot = Some(core("crash-gcc-o0")));
    assert!(matches!(
        Debugger::open_core(&not_directory),
        Err(Error::CoreModuleSearch { path, error })
            if path.ends_with("crash-gcc-o0") && error.kind() == std::io::ErrorKind::NotADirectory
    ));
    let absent = foreign(|options| options.module_paths = vec![root.path().join("absent")]);
    assert!(matches!(
        Debugger::open_core(&absent),
        Err(Error::CoreModuleSearch { path, error })
            if path.ends_with("absent") && error.kind() == std::io::ErrorKind::NotFound
    ));
    let not_directory = foreign(|options| options.module_paths = vec![core("crash-gcc-o0")]);
    assert!(matches!(
        Debugger::open_core(&not_directory),
        Err(Error::CoreModuleSearch { error, .. })
            if error.kind() == std::io::ErrorKind::NotADirectory
    ));
}

#[tokio::test]
async fn module_paths_supply_files_by_name_then_by_build_id() {
    let modules = foreign_modules().await;
    let (_, executable_file) = named(&modules, "crash-gcc-o0");
    let (_, library_file) = named(&modules, "libcrash.so");
    let (_, libc_file) = named(&modules, "libc.so.6");
    let canonical = |path: &Path| path.canonicalize().expect("canonical path");

    let by_name = ScratchDir::new("module-path-names");

    for (name, source) in [
        ("crash-gcc-o0", &executable_file),
        ("libcrash.so", &library_file),
        ("libc.so.6", &libc_file),
    ] {
        fs::copy(source, by_name.path().join(name)).unwrap();
    }

    let scenario = Scenario::open_core(
        "module path names",
        &foreign(|options| options.module_paths = vec![by_name.path().to_owned()]),
    );
    let info = core_info(&scenario);

    for name in ["crash-gcc-o0", "libcrash.so", "libc.so.6"] {
        assert_eq!(
            loaded_from(&info, name),
            (
                canonical(&by_name.path().join(name)),
                ModuleIdentity::BuildId
            )
        );
    }

    let (pthread, identity) = loaded_from(&info, "libpthread.so.0");
    assert!(!pthread.starts_with(canonical(by_name.path())));
    assert_eq!(identity, ModuleIdentity::BuildId);
    assert_eq!(
        signed(&variable(&scenario, "crash_library_value").await),
        321
    );

    let (_, names) = named_frames(&scenario).await;
    assert_eq!(names[2].0, "libc.so.6", "{names:#?}");
    scenario.shutdown().await;

    let renamed = ScratchDir::new("module-path-build-ids");

    for (name, source) in [
        ("app", &executable_file),
        ("libcrash.so.1", &library_file),
        ("libc-other.so", &libc_file),
        ("libcrash.so", &core("libcrash-rebuilt.so")),
    ] {
        fs::copy(source, renamed.path().join(name)).unwrap();
    }

    fs::create_dir(renamed.path().join("crash-gcc-o0")).unwrap();

    let scenario = Scenario::open_core(
        "module path build-ids",
        &foreign(|options| {
            options.module_paths = vec![renamed.path().to_owned()];
        }),
    );
    let info = core_info(&scenario);

    for (recorded, file) in [
        ("crash-gcc-o0", "app"),
        ("libcrash.so", "libcrash.so.1"),
        ("libc.so.6", "libc-other.so"),
    ] {
        assert_eq!(
            loaded_from(&info, recorded),
            (
                canonical(&renamed.path().join(file)),
                ModuleIdentity::BuildId
            )
        );
    }

    scenario.shutdown().await;
}

#[tokio::test]
async fn unproven_module_files_are_errors_only_at_their_recorded_paths() {
    let modules = foreign_modules().await;
    let (_, executable_file) = named(&modules, "crash-gcc-o0");
    let (_, libc_file) = named(&modules, "libc.so.6");

    let decoys = ScratchDir::new("module-path-decoys");
    fs::copy(&executable_file, decoys.path().join("crash-gcc-o0")).unwrap();
    fs::copy(&libc_file, decoys.path().join("libc.so.6")).unwrap();
    fs::copy(
        core("libcrash-rebuilt.so"),
        decoys.path().join("libcrash.so"),
    )
    .unwrap();
    let strict = foreign(|options| options.module_paths = vec![decoys.path().to_owned()]);
    let refused = Debugger::open_core(&strict);
    assert!(
        matches!(&refused, Err(Error::CoreModuleMismatch { path, .. })
            if path.ends_with("core-foreign/libcrash.so")),
        "{:?}",
        refused.err()
    );
    let allowed = Scenario::open_core(
        "module path mismatch",
        &CoreDumpOptions {
            allow_module_mismatch: true,
            ..strict
        },
    );

    let (path, identity) = loaded_from(&core_info(&allowed), "libcrash.so");
    assert!(
        path.ends_with("core-foreign/libcrash.so"),
        "{}",
        path.display()
    );
    assert!(matches!(identity, ModuleIdentity::Mismatched { .. }));
    assert_eq!(
        signed(&variable(&allowed, "crash_library_value").await),
        321
    );
    allowed.shutdown().await;

    let root = ScratchDir::new("sysroot-without-library");

    for (recorded, original) in &modules {
        if !recorded.ends_with("libcrash.so") {
            place(root.path(), recorded, original);
        }
    }

    let searched = foreign(|options| {
        options.sysroot = Some(root.path().to_owned());
        options.module_paths = vec![decoys.path().to_owned()];
    });
    let scenario = Scenario::open_core("searched mismatch", &searched);
    let library = core_info(&scenario)
        .modules
        .iter()
        .find(|module| module.recorded_path.ends_with("libcrash.so"))
        .expect("library is recorded")
        .state
        .clone();
    assert_eq!(library, CoreModuleState::Missing);
    assert!(matches!(
        scenario.handle().variable("crash_library_tls").await,
        Err(Error::VariableNotFound(_))
    ));
    scenario.shutdown().await;

    let allowed = Scenario::open_core(
        "allowed searched mismatch",
        &CoreDumpOptions {
            allow_module_mismatch: true,
            ..searched
        },
    );

    let (path, identity) = loaded_from(&core_info(&allowed), "libcrash.so");
    assert_eq!(
        path,
        decoys.path().join("libcrash.so").canonicalize().unwrap()
    );
    assert!(matches!(identity, ModuleIdentity::Mismatched { .. }));
    allowed.shutdown().await;
}

#[tokio::test]
async fn executables_found_nowhere_name_the_search_and_the_build_id_to_supply() {
    let modules = foreign_modules().await;
    let (_, executable_file) = named(&modules, "crash-gcc-o0");

    let empty = ScratchDir::new("empty-sysroot");
    let unavailable = Debugger::open_core(&foreign(|options| {
        options.sysroot = Some(empty.path().to_owned());
        options.module_paths = vec![empty.path().to_owned()];
    }));

    let expected_build_id = hex(&build_id(&executable_file));
    assert!(
        matches!(&unavailable, Err(Error::CoreExecutableUnavailable(message))
            if message.contains(&format!("(build-id {expected_build_id}) does not exist under the sysroot"))
                && message.contains("no module path holds a file matching it")),
        "{:?}",
        unavailable.err()
    );

    let explicit = Scenario::open_core(
        "explicit executable with sysroot",
        &foreign(|options| {
            options.sysroot = Some(empty.path().to_owned());
            options.executable = Some(executable_file.clone());
        }),
    );

    assert_eq!(
        loaded_from(&core_info(&explicit), "crash-gcc-o0"),
        (
            executable_file.canonicalize().unwrap(),
            ModuleIdentity::BuildId
        )
    );
    explicit.shutdown().await;
}

async fn thread_tls(scenario: &Scenario) -> Vec<[(i128, u64); 2]> {
    let snapshot = scenario
        .operation("snapshot", scenario.handle().snapshot())
        .await;
    let mut threads = Vec::new();

    for thread in snapshot.threads.iter() {
        scenario
            .operation("select", scenario.handle().select_context(thread.id))
            .await;
        let mut located = [(0, 0); 2];

        for (slot, name) in located.iter_mut().zip(["crash_tls", "crash_library_tls"]) {
            let variable = variable(scenario, name).await;
            let VariableState::Available {
                source: VariableValueSource::Memory(address),
                ..
            } = variable.state
            else {
                panic!("{name} is not in memory: {variable:?}");
            };
            *slot = (signed(&variable), address.get());
        }

        threads.push(located);
    }

    threads.sort_unstable();
    threads
}

fn tls_values(threads: &[[(i128, u64); 2]]) -> Vec<[i128; 2]> {
    threads
        .iter()
        .map(|[(main, _), (library, _)]| [*main, *library])
        .collect()
}

#[tokio::test]
async fn core_tls_is_located_through_the_c_librarys_own_descriptors() {
    let expected = [[100, 654], [101, 655], [102, 656], [103, 657]];
    let scenario = open_core("crash-gcc-o0-segv.core");
    assert_eq!(tls_values(&thread_tls(&scenario).await), expected);
    scenario.shutdown().await;

    let (_directory, path) = edited(
        "unset-thread-pointer",
        "crash-gcc-o0-segv.core",
        "edited.core",
        |bytes| {
            let fs_base = first_prstatus(bytes) + PRSTATUS_REGISTERS + 21 * 8;
            bytes[fs_base..fs_base + 8].fill(0);
        },
    );
    let unset = Scenario::open_core("unset thread pointer", &CoreDumpOptions::new(path));
    let reason = match variable(&unset, "crash_tls").await.state {
        VariableState::Unavailable(reason) => reason.to_string(),
        state => panic!("TLS without a thread pointer was available: {state:?}"),
    };

    assert!(
        reason.ends_with("the thread has not allocated the module's TLS block"),
        "{reason}"
    );
    unset.shutdown().await;

    let modules = foreign_modules().await;
    let originals = ScratchDir::new("foreign-tls");

    for name in ["crash-gcc-o0", "libcrash.so", "libc.so.6"] {
        fs::copy(named(&modules, name).1, originals.path().join(name)).unwrap();
    }

    let foreign_scenario = Scenario::open_core(
        "foreign TLS",
        &foreign(|options| options.module_paths = vec![originals.path().to_owned()]),
    );
    assert_eq!(tls_values(&thread_tls(&foreign_scenario).await), expected);
    foreign_scenario.shutdown().await;
}

#[tokio::test]
async fn cores_locate_every_threads_tls_in_every_module_on_each_c_library() {
    for (name, plugin, threads) in [
        ("tls-modules-musl-gcc-o0.core", true, 3),
        ("tls-modules-musl-clang-static-pie.core", false, 3),
        ("tls-modules-gcc-static.core", false, 3),
        ("tls-modules-single-thread-clang-static.core", false, 1),
        ("tls-modules-glibc2.27.core", true, 3),
        ("tls-modules-glibc2.31.core", true, 3),
        ("tls-modules-glibc2.35.core", true, 3),
    ] {
        let mut scenario = open_core(name);
        support::assert_tls_modules(&mut scenario, name, plugin, threads).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn vdso_images_the_dump_lost_are_missing_rather_than_guessed() {
    const FIXTURE: &str = "vdso-gcc-o0-time.core";
    let vdso = |info: &CoreDumpInfo| {
        info.modules
            .iter()
            .find(|module| module.recorded_path.as_os_str() == support::VDSO)
            .unwrap_or_else(|| panic!("no vDSO in {info:#?}"))
            .clone()
    };

    let reference = open_core(FIXTURE);
    let start = vdso(&core_info(&reference)).start.get();
    let (trace, _) = named_frames(&reference).await;
    let fault = trace.frames[0]
        .instruction
        .expect("a thread's frame has an instruction");
    reference.shutdown().await;

    let edits: [(&str, SegmentEdit); 3] = [
        ("unsaved", |bytes, header| {
            bytes[header + PHDR_FILESZ..header + PHDR_FILESZ + 8]
                .copy_from_slice(&0_u64.to_le_bytes());
        }),
        ("truncated", |bytes, header| {
            let past_end = u64::try_from(bytes.len()).unwrap() + 4096;
            bytes[header + PHDR_OFFSET..header + PHDR_OFFSET + 8]
                .copy_from_slice(&past_end.to_le_bytes());
        }),
        ("overwritten", |bytes, header| {
            let offset = u64::from_le_bytes(
                bytes[header + PHDR_OFFSET..header + PHDR_OFFSET + 8]
                    .try_into()
                    .unwrap(),
            );
            bytes[usize::try_from(offset).unwrap()] = 0;
        }),
    ];

    for (name, edit) in edits {
        let (_scratch, path) = edited(name, FIXTURE, "edited.core", |bytes| {
            let (header, _, _) = load_headers(bytes)
                .into_iter()
                .find(|&(_, segment, _)| segment == start)
                .expect("a load segment holds the vDSO");
            edit(bytes, header);
        });

        let scenario = Scenario::open_core(name, &CoreDumpOptions::new(path));
        let info = core_info(&scenario);
        let missing = vdso(&info);
        assert_eq!(missing.state, CoreModuleState::Missing, "{name}");
        assert_eq!(missing.start.get(), start, "{name}");

        assert!(
            loaded_identity(&info, "vdso-gcc-o0").is_verified(),
            "{name}: {info:#?}"
        );

        let (trace, frames) = named_frames(&scenario).await;
        assert!(
            trace.frames.len() == 1 && trace.frames[0].instruction == Some(fault),
            "{name}: {trace:#?}"
        );
        assert_eq!(frames[0].0, "?", "{name}");
        assert!(trace.frames[0].symbol.is_none(), "{name}");
        assert_eq!(
            trace.termination,
            UnwindTermination::ModuleNotFound { address: fault },
            "{name}"
        );
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn a_cores_stacks_moved_into_unused_stack_do_not_end_whole() {
    cores_stacks_moved_into_unused_stack_do_not_end_whole("crash-gcc-o0-segv.core", 1 + WORKERS)
        .await;
}

#[tokio::test]
async fn a_musl_cores_stacks_moved_into_unused_stack_do_not_end_whole() {
    cores_stacks_moved_into_unused_stack_do_not_end_whole("tls-modules-musl-gcc-o0.core", 3).await;
}

async fn cores_stacks_moved_into_unused_stack_do_not_end_whole(name: &str, threads: u64) {
    use microscope::{StackFrameId, StopContext};

    const REGISTERS: usize = 112;
    const RBP: usize = 4;
    const RSP: usize = 19;

    async fn terminations(scenario: &mut Scenario) -> Vec<UnwindTermination> {
        let snapshot = scenario.snapshot().await;
        let InferiorState::Stopped { stop_id, .. } = snapshot.inferior else {
            panic!("not stopped: {:?}", snapshot.inferior);
        };
        let mut ends = Vec::new();
        for thread in snapshot.threads.iter() {
            let view = scenario.handle().at(StopContext {
                stop: stop_id,
                execution: thread.id.into(),
                frame: StackFrameId::INNERMOST,
            });
            ends.push(
                scenario
                    .operation("backtrace", view.backtrace())
                    .await
                    .termination,
            );
        }
        ends
    }

    let mut reference = open_core(name);
    let before = terminations(&mut reference).await;
    assert_eq!(before.len() as u64, threads);
    assert!(
        before.iter().all(|end| *end == UnwindTermination::Complete),
        "{before:?}"
    );
    reference.shutdown().await;

    let mut bytes = fs::read(core(name)).expect("read fixture");
    let header = elf::FileHeader64::<Endianness>::parse(bytes.as_slice()).expect("core header");
    let endian = header.endian().expect("core endianness");
    let mut statuses = Vec::new();
    for program in header
        .program_headers(endian, bytes.as_slice())
        .expect("program headers")
    {
        let Some(mut notes) = program
            .notes(endian, bytes.as_slice())
            .expect("the core's notes")
        else {
            continue;
        };
        while let Some(note) = notes.next().expect("a note") {
            if note.n_type(endian) == elf::NT_PRSTATUS {
                let offset = note.desc().as_ptr() as usize - bytes.as_ptr() as usize;
                statuses.push(offset + REGISTERS);
            }
        }
    }
    assert_eq!(statuses.len(), before.len());
    for registers in statuses {
        let word = |index: usize| registers + index * 8..registers + index * 8 + 8;
        let stack = u64::from_le_bytes(bytes[word(RSP)].try_into().unwrap());
        let moved = (stack - 0x8000).to_le_bytes();
        bytes[word(RSP)].copy_from_slice(&moved);
        bytes[word(RBP)].copy_from_slice(&moved);
    }

    let directory = ScratchDir::new("post-mortem-moved-stacks");
    let path = directory.path().join("moved.core");
    fs::write(&path, bytes).expect("write the core");
    let mut scenario = Scenario::open_core("moved stacks", &CoreDumpOptions::new(path));
    let after = terminations(&mut scenario).await;
    assert!(
        after
            .iter()
            .all(|end| matches!(end, UnwindTermination::InvalidCaller { .. })),
        "{after:?}"
    );
    scenario.shutdown().await;
}
