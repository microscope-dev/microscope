#[cfg(target_os = "linux")]
use std::path::Path;

use super::*;

fn interpreted(thread: u64, frames: &[(&str, bool)]) -> InterpretedStacks {
    InterpretedStacks {
        threads: vec![runtime_model::InterpretedThread {
            thread: crate::ThreadId::new(thread),
            interpreter: 0,
            frames: 0..frames.len(),
            end: None,
        }],
        frames: frames
            .iter()
            .map(|&(function, outermost)| runtime_model::InterpretedFrame {
                frame: VirtualAddress::new(0x1000),
                language: crate::SourceLanguage::Python,
                function: Some(function.into()),
                place: Some(crate::RecordedPlace {
                    path: "main.py".into(),
                    line: 3,
                    column: 0,
                }),
                problem: None,
                first_line: Some(1),
                outermost,
                role: CodeRole::Ordinary,
            })
            .collect(),
    }
}

fn placed(placed: &(Vec<InterpretedCall>, Option<Truncation>)) -> Vec<(&str, u32)> {
    placed
        .0
        .iter()
        .map(|call| (call.function.as_ref(), call.before))
        .collect()
}

#[test]
fn interpreted_frames_go_before_their_activations_or_say_why_not() {
    let thread = crate::ThreadId::new(5);
    let stacks = interpreted(5, &[("inner", false), ("middle", true), ("outer", true)]);
    let found = place(&stacks, thread, &[2, 6], 9, true);
    assert_eq!(placed(&found), [("inner", 2), ("middle", 2), ("outer", 6)]);
    assert_eq!(found.1, None);

    // Truncated native stack with more segments than activations: pair from the
    // innermost end, place leftover outer callers past the truncated native end.
    let found = place(&stacks, thread, &[2], 9, false);
    assert_eq!(placed(&found), [("inner", 2), ("middle", 2), ("outer", 9)]);
    assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

    // Complete native stack with more segments than activations: extra innermost
    // segment sits at the leaf, outer segment pairs with the activation.
    let found = place(&stacks, thread, &[2], 9, true);
    assert_eq!(placed(&found), [("inner", 0), ("middle", 0), ("outer", 2)]);
    assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

    // More activations than segments: pair from the innermost end.
    let found = place(&stacks, thread, &[2, 6, 8], 9, true);
    assert_eq!(placed(&found), [("inner", 2), ("middle", 2), ("outer", 6)]);
    assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

    let mut ended = stacks.clone();
    ended.threads[0].end = Some("unreadable".into());
    assert_eq!(
        place(&ended, thread, &[2, 6], 9, true).1,
        Some(Truncation::InterpretedEnded)
    );

    let mut doubled = stacks.clone();
    doubled.threads.push(doubled.threads[0].clone());
    let found = place(&doubled, thread, &[2, 6], 9, true);
    assert_eq!(found.0.len(), 6);
    assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

    let other = crate::ThreadId::new(6);
    assert_eq!(
        place(&stacks, other, &[2], 9, true),
        (Vec::new(), Some(Truncation::InterpretedUnknown))
    );
    assert_eq!(place(&stacks, other, &[], 9, true), (Vec::new(), None));
}

#[cfg(target_os = "linux")]
#[test]
fn stacks_unwound_through_modules_since_read_again_are_unwound_again() {
    let own = std::process::id();
    let process = Pid::new(own);
    let mut stacks = Stacks::default();
    let executable = std::fs::read_link("/proc/self/exe").expect("this process's file");
    let mapped = crate::backend::process_mappings(own)
        .expect("this process's mappings")
        .into_iter()
        .find(|mapped| {
            mapped.executable && mapped.path == executable.as_os_str().as_encoded_bytes()
        })
        .expect("this process maps its file's code");
    stacks.mapped(&decode::Mmap {
        pid: process,
        start: mapped.start,
        length: mapped.end - mapped.start,
        file_offset: mapped.file_offset,
        inode: Some(mapped.inode),
        executable: true,
        path: &mapped.path,
        time: 0,
    });

    let registers = [(
        crate::unwind::PROGRAM_COUNTER,
        nix::libc::getpid as *const () as usize as u64,
    )];
    let sample = SampledState {
        registers: &registers,
        stack: &[],
        chain: &[],
        others: None,
    };
    let mut rules = FrameRules::default();
    let first = stacks.unwinding(process, None);
    let second = stacks.unwinding(process, None);
    let (first, second) = (
        (first.unwind(&mut rules, sample), first),
        (second.unwind(&mut rules, sample), second),
    );
    assert!(
        first.0.0.last().is_some_and(|frame| frame.module.is_none()),
        "the C library's code was in a module: {:?}",
        first.0
    );

    let first = stacks.finish_sampled(process, sample, (&first.1, first.0), None);
    let second = stacks.finish_sampled(process, sample, (&second.1, second.0), None);
    assert_ne!(
        first.truncated,
        Some(Truncation::UnmappedAddress as u8),
        "the modules were not read again"
    );
    assert_eq!(second, first);
}

#[cfg(target_os = "linux")]
#[test]
fn the_vdso_and_a_file_read_after_it_have_their_own_images() {
    let mut stacks = Stacks::default();
    let (vdso, _) = stacks.vdso().expect("microscope's own vDSO is readable");
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/basic");
    let file = stacks.image(&file, 0);
    let id = |image: &Image| image.info().map(|info| info.image.id());
    assert!(id(&vdso).is_some() && id(&file).is_some());
    assert_ne!(id(&vdso), id(&file));
}

#[cfg(target_os = "linux")]
#[test]
fn unhit_mapped_images_stay_unloaded_until_touched_and_share_cached_tables() {
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // Use a private cache directory when possible so concurrent test processes
    // touching the shared `MICROSCOPE_CACHE_DIR` cannot bump file mtime/ctime
    // via `utimensat` between the two loads and invalidate the live-hit stamp.
    let private_dir = TempDir(std::env::temp_dir().join(format!(
        "microscope-syscall-stacks-cache-{}",
        std::process::id()
    )));
    let private_cache = crate::cache::configure(Some(crate::cache::Setting::Directory(
        private_dir.0.clone(),
    )))
    .is_ok();

    let mut stacks = Stacks::default();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/basic");
    let file = if fixture.exists() {
        fixture
    } else {
        std::env::current_exe().expect("current_exe")
    };
    let lazy = stacks.image(&file, 0);
    assert!(
        !lazy.is_loaded(),
        "registering a mapped library must not eagerly load DebugInfo"
    );

    // Trigger lazy load and verify it succeeds and populates identity + DebugInfo.
    let info = lazy.info().expect("lazy load resolves DebugInfo");
    assert!(lazy.is_loaded());
    assert!(lazy.identity().is_some());

    // A second load through `load_profile_module_file` with an active private
    // cache shares the underlying validated `Image` tables (Arc::ptr_eq).
    let (opened, len) = crate::debug_info::elf_file::open_checked(&file).expect("open");
    let digest = crate::debug_info::elf_file::streaming_digest(&opened, len).expect("digest");
    let (second, _) = crate::debug_info::load_profile_module_file(
        &file,
        &opened,
        len,
        digest,
        crate::ModuleImageId::new(999),
        &stacks.search,
    )
    .expect("second load");
    if private_cache {
        assert!(
            Arc::ptr_eq(info.image.tables(), second.image.tables()),
            "profiler and syscall_stacks must share validated image tables"
        );
    } else {
        assert_eq!(
            info.image.tables().as_bytes(),
            second.image.tables().as_bytes()
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn exited_and_execed_processes_symbolize_until_their_buffered_events_are_reaped() {
    let own = std::process::id();
    let process = Pid::new(own);
    let mut stacks = Stacks::default();
    let executable = std::fs::read_link("/proc/self/exe").expect("this process's file");
    let mapped = crate::backend::process_mappings(own)
        .expect("this process's mappings")
        .into_iter()
        .find(|mapped| {
            mapped.executable && mapped.path == executable.as_os_str().as_encoded_bytes()
        })
        .expect("this process maps its file's code");
    stacks.mapped(&decode::Mmap {
        pid: process,
        start: mapped.start,
        length: mapped.end - mapped.start,
        file_offset: mapped.file_offset,
        inode: Some(mapped.inode),
        executable: true,
        path: &mapped.path,
        time: 0,
    });

    let pc = mapped.start + 16;
    let call_stack = CallStack {
        addresses: vec![pc].into(),
        interpreted: Vec::new().into(),
        truncated: None,
    };

    // Pre-exec mappings remain available to capture() after execed(), while active unwinding
    // sees a clean slate until post-exec mappings arrive.
    stacks.execed(process);
    assert!(stacks.mapping_at(process, pc).is_none());
    let mut builder = CaptureBuilder::new();
    stacks.capture(process, &call_stack, &mut builder);
    assert_ne!(builder.frames()[0].module, NONE);

    // Post-exit mappings survive mark_exited() and are freed only once reap_exited() observes
    // no retained events for the process.
    stacks.mapped(&decode::Mmap {
        pid: process,
        start: mapped.start,
        length: mapped.end - mapped.start,
        file_offset: mapped.file_offset,
        inode: Some(mapped.inode),
        executable: true,
        path: &mapped.path,
        time: 1,
    });
    stacks.mark_exited(process);
    stacks.reap_exited(&std::collections::BTreeSet::from([process]));
    assert!(stacks.mapping_at(process, pc).is_some());

    let mut after_exit = CaptureBuilder::new();
    stacks.capture(process, &call_stack, &mut after_exit);
    assert_ne!(after_exit.frames()[0].module, NONE);

    stacks.reap_exited(&std::collections::BTreeSet::new());
    assert!(stacks.mapping_at(process, pc).is_none());
    assert!(stacks.retired_mapping_at(process, pc).is_none());
}

#[test]
fn stored_code_cache_hits_and_clears_on_exec_and_forget() {
    let mut stacks = Stacks::default();
    let pid_a = Pid::new(2001);
    let pid_b = Pid::new(2002);
    let image_id = ModuleImageId::new(7);
    let key_a = (pid_a, image_id, 0x10_000_u64, 0x40_000_u64, 0x80_000_u64);
    let key_b = (pid_b, image_id, 0x20_000_u64, 0x50_000_u64, 0x90_000_u64);
    let expected_a = vec![(ImageAddress::new(0x1000), ImageAddress::new(0x2000))];
    let expected_b = vec![(ImageAddress::new(0x3000), ImageAddress::new(0x4000))];

    let mut calls_a = 0_usize;
    for _ in 0..3 {
        let got = stacks.cached_stored_code(key_a, || {
            calls_a += 1;
            expected_a.clone()
        });
        assert_eq!(got, expected_a);
    }
    assert_eq!(calls_a, 1);

    let mut calls_b = 0_usize;
    let got_b = stacks.cached_stored_code(key_b, || {
        calls_b += 1;
        expected_b.clone()
    });
    assert_eq!(got_b, expected_b);
    assert_eq!(calls_b, 1);

    // `execed` invalidates only `pid_a`.
    stacks.execed(pid_a);
    let refreshed_a = vec![(ImageAddress::new(0x5000), ImageAddress::new(0x6000))];
    assert_eq!(
        stacks.cached_stored_code(key_a, || {
            calls_a += 1;
            refreshed_a.clone()
        }),
        refreshed_a
    );
    assert_eq!(calls_a, 2);
    assert_eq!(
        stacks.cached_stored_code(key_b, || {
            calls_b += 1;
            Vec::new()
        }),
        expected_b
    );
    assert_eq!(calls_b, 1);

    // `forget` invalidates `pid_b`.
    stacks.forget(pid_b);
    assert_eq!(
        stacks.cached_stored_code(key_b, || {
            calls_b += 1;
            expected_b.clone()
        }),
        expected_b
    );
    assert_eq!(calls_b, 2);
}

struct SyntheticBoundaryUnwind;

impl crate::debug_info::UnwindInfo for SyntheticBoundaryUnwind {
    fn cfa(
        &self,
        address: ImageAddress,
        _registers: &crate::unwind::RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> Result<VirtualAddress, crate::UnwindTermination> {
        Err(crate::UnwindTermination::NoUnwindInfo {
            address: VirtualAddress::new(address.get()),
        })
    }

    fn unwind(
        &self,
        address: ImageAddress,
        _registers: &crate::unwind::RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> Result<crate::unwind::UnwindStep, crate::UnwindTermination> {
        Err(crate::UnwindTermination::NoUnwindInfo {
            address: VirtualAddress::new(address.get()),
        })
    }

    fn frame_pointer_rule(&self, address: ImageAddress) -> FramePointerRule {
        let a = address.get();
        // 0x2000..0x2040: func_a (has FDE)
        // 0x2040..0x2080: func_b (adjacent after noreturn call, has FDE)
        // 0x2080..0x2100: int3 padding (NO FDE)
        // 0x2100..0x2140: Builtins_InterpreterEnterAtNextBytecode (has FDE)
        if (0x2000..0x2080).contains(&a) || (0x2100..0x2140).contains(&a) {
            FramePointerRule::Kept
        } else {
            FramePointerRule::NoUnwindInfo
        }
    }
}

#[test]
fn caller_frame_falls_back_from_pc_minus_1_only_when_pc_minus_1_lacks_unwind_info() {
    use crate::ModuleImage;
    use microscope_core::{
        AddressRange, CodeRole, ImageAddress, LoadBias, LoadedModule, ModuleId, ModuleImageId,
        SymbolBinding, SymbolExtent, SymbolExtentProvenance, SymbolId, SymbolInfo, SymbolKind,
        TargetDescription, VirtualAddress,
    };

    let make_sym = |id: u32, name: &str, start: u64, len: u64| SymbolInfo {
        id: SymbolId::new(id),
        name: name.into(),
        kind: SymbolKind::Function,
        binding: SymbolBinding::Global,
        exported: true,
        address: ImageAddress::new(start),
        extent: Some(SymbolExtent {
            range: AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(start + len),
            },
            provenance: SymbolExtentProvenance::Declared,
        }),
        storage: None,
        role: CodeRole::Ordinary,
    };

    let image = Arc::new(ModuleImage::new(
        std::path::PathBuf::from("/usr/bin/node"),
        TargetDescription::X86_64,
        AddressRange {
            start: ImageAddress::new(0x1000),
            end: ImageAddress::new(0x3000),
        },
        crate::model::ModuleMetadata {
            symbols: vec![
                make_sym(0, "func_a", 0x2000, 0x40),
                make_sym(1, "func_b", 0x2040, 0x40),
                make_sym(2, "Builtins_InterpreterEnterAtNextBytecode", 0x2100, 0x40),
            ],
            ..crate::model::ModuleMetadata::default()
        },
    ));
    let info = Arc::new(DebugInfo {
        variables: Arc::new(crate::debug_info::DwarfVariableInfo::new(&image)),
        image,
        unwind: Arc::new(SyntheticBoundaryUnwind),
    });
    let pid = Pid::new(9001);
    let mapped = Mapped {
        start: 0x1000,
        end: 0x3000,
        path: Arc::from("/usr/bin/node"),
        loaded: LoadedModule {
            id: ModuleId::new(1),
            image: ModuleImageId::new(1),
            load_bias: LoadBias::default(),
            window: None,
        },
        image: Image::new(Some(info), None, None),
        generated: false,
        anonymous: false,
    };
    let mut stacks = Stacks::default();
    stacks.processes.insert(pid, Arc::new(vec![mapped]));

    // Builtin entry preceded by padding (0x20ff has NoUnwindInfo): falls back to 0x2100.
    let deopt = stacks.frame(pid, 0x2100, false);
    assert_eq!(deopt.address, VirtualAddress::new(0x2100));
    assert_eq!(
        deopt.symbol.as_ref().map(|(n, o)| (n.as_ref(), *o)),
        Some(("Builtins_InterpreterEnterAtNextBytecode", 0))
    );

    // Noreturn call at end of func_a returning to 0x2040 (first byte of func_b):
    // 0x203f has an FDE, so it MUST keep pc - 1 and resolve to func_a!
    let noreturn = stacks.frame(pid, 0x2040, false);
    assert_eq!(noreturn.address, VirtualAddress::new(0x203f));
    assert_eq!(
        noreturn.symbol.as_ref().map(|(n, o)| (n.as_ref(), *o)),
        Some(("func_a", 0x3f))
    );
}

#[test]
fn v8_unreadable_cross_check_distinguishes_no_fp_libc_from_mid_js_truncation() {
    let natives = [
        (VirtualAddress::new(0x1000), Some(0x7000), NativeV8::Active),
        (VirtualAddress::new(0x2000), Some(0x7080), NativeV8::Active),
        (VirtualAddress::new(0x3000), Some(0x7100), NativeV8::Entry),
        (VirtualAddress::new(0x4000), None, NativeV8::None),
    ];

    assert!(!v8_unreadable_truncated(
        true,
        &natives,
        &[
            (0x7000, VirtualAddress::new(0x1000)),
            (0x7080, VirtualAddress::new(0x2000)),
        ]
    ));
    assert!(v8_unreadable_truncated(
        true,
        &natives,
        &[(0x7000, VirtualAddress::new(0x1000))]
    ));
    assert!(v8_unreadable_truncated(true, &natives, &[]));
    for entry in [
        "Builtins_JSEntry",
        "Builtins_JSEntryTrampoline",
        "Builtins_JSConstructEntry",
        "Builtins_JSConstructEntryTrampoline",
        "Builtins_JSRunMicrotasksEntry",
        "Builtins_RunMicrotasks",
        "Builtins_RunMicrotasksTrampoline",
        "Builtins_PromiseFulfillReactionJob",
        "Builtins_PromiseRejectReactionJob",
        "Builtins_PromiseResolveThenableJob",
        "Builtins_AsyncFunctionAwaitResolveClosure",
        "Builtins_AsyncFunctionAwaitRejectClosure",
        "Builtins_AsyncGeneratorAwaitResolveClosure",
        "Builtins_AsyncGeneratorAwaitRejectClosure",
        "Builtins_AsyncGeneratorYieldWithAwaitResolveClosure",
    ] {
        assert!(is_v8_entry_builtin(entry), "{entry} should be Entry");
    }
    for active in [
        "Builtins_InterpreterEntryTrampoline",
        "Builtins_CallFunction",
        "Builtins_Call_ReceiverIsNullOrUndefined",
        "Builtins_CEntry_Return1_ArgvOnStack_NoBuiltinExit",
    ] {
        assert!(!is_v8_entry_builtin(active), "{active} must remain Active");
    }

    // Promise/microtask callback stack on Debian/Alpine (no-FP libc):
    // busyInPromise -> PromiseFulfillReactionJob -> RunMicrotasks -> JSRunMicrotasksEntry -> libc
    let promise_natives = [
        (VirtualAddress::new(0x1000), Some(0x7000), NativeV8::Active),
        (VirtualAddress::new(0x2000), Some(0x7080), NativeV8::Entry),
        (VirtualAddress::new(0x3000), Some(0x7100), NativeV8::Entry),
        (VirtualAddress::new(0x4000), Some(0x7180), NativeV8::Entry),
        (VirtualAddress::new(0x5000), None, NativeV8::None),
    ];
    assert!(!v8_unreadable_truncated(
        true,
        &promise_natives,
        &[(0x7000, VirtualAddress::new(0x1000))]
    ));

    // Builtins_CEntry epilogue (after `leave`, before `ret`) shares the caller's
    // frame pointer (0x7000) with `busyInPromise` while IP is still in CEntry.
    let centry_epilogue = [
        (VirtualAddress::new(0x0900), Some(0x7000), NativeV8::Active),
        (VirtualAddress::new(0x1000), Some(0x7000), NativeV8::Active),
        (VirtualAddress::new(0x2000), Some(0x7080), NativeV8::Entry),
        (VirtualAddress::new(0x3000), Some(0x7100), NativeV8::Entry),
        (VirtualAddress::new(0x4000), Some(0x7180), NativeV8::Entry),
        (VirtualAddress::new(0x5000), None, NativeV8::None),
    ];
    assert!(!v8_unreadable_truncated(
        true,
        &centry_epilogue,
        &[(0x7000, VirtualAddress::new(0x0900))]
    ));
}
