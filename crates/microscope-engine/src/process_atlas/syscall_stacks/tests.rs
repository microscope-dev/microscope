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
    let found = place(&stacks, thread, &[2, 6], 9);
    assert_eq!(placed(&found), [("inner", 2), ("middle", 2), ("outer", 6)]);
    assert_eq!(found.1, None);

    let found = place(&stacks, thread, &[2], 9);
    assert_eq!(placed(&found), [("inner", 9), ("middle", 9), ("outer", 9)]);
    assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

    let mut ended = stacks.clone();
    ended.threads[0].end = Some("unreadable".into());
    assert_eq!(
        place(&ended, thread, &[2, 6], 9).1,
        Some(Truncation::InterpretedEnded)
    );

    let mut doubled = stacks.clone();
    doubled.threads.push(doubled.threads[0].clone());
    let found = place(&doubled, thread, &[2, 6], 9);
    assert_eq!(found.0.len(), 6);
    assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

    let other = crate::ThreadId::new(6);
    assert_eq!(
        place(&stacks, other, &[2], 9),
        (Vec::new(), Some(Truncation::InterpretedUnknown))
    );
    assert_eq!(place(&stacks, other, &[], 9), (Vec::new(), None));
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
    let id = |image: &Image| image.info.as_ref().map(|info| info.image.id());
    assert!(id(&vdso).is_some() && id(&file).is_some());
    assert_ne!(id(&vdso), id(&file));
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
