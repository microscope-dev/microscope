use std::fs;
use std::path::Path;

use crate::protocol::{ControlRequest, InspectRequest, Request};

use super::executable::interpreter_line;
use super::*;

fn interpreter_of(head: &[u8]) -> Option<PathBuf> {
    let directory = std::env::temp_dir().join(format!(
        "microscope-interpreter-{}-{}",
        std::process::id(),
        head.len()
    ));
    fs::create_dir_all(&directory).expect("make a directory");
    let script = directory.join("script");
    fs::write(&script, head).expect("write a script");
    let interpreter = interpreter_line(&script).expect("read the script");
    fs::remove_dir_all(&directory).expect("remove the directory");
    interpreter
}

#[test]
fn an_interpreter_is_the_first_word_after_the_marker() {
    for (head, interpreter) in [
        (
            &b"#!/usr/bin/env node\nconsole.log(1)\n"[..],
            Some("/usr/bin/env"),
        ),
        (
            b"#! \t/usr/bin/env -S node --no-warnings\n",
            Some("/usr/bin/env"),
        ),
        (b"#!/bin/sh", Some("/bin/sh")),
        (b"#!\n", None),
        (b"#!  \n/bin/sh\n", None),
        (b"echo hi\n", None),
        (b"\x7fELF\x02\x01\x01", None),
        (b"", None),
    ] {
        assert_eq!(
            interpreter_of(head).as_deref(),
            interpreter.map(Path::new),
            "{}",
            String::from_utf8_lossy(head)
        );
    }
}

#[test]
fn an_interpreter_line_ends_where_the_kernel_stops_reading() {
    let mut head = b"#!/".to_vec();
    head.extend(std::iter::repeat_n(b'a', 400));
    let interpreter = interpreter_of(&head).expect("an interpreter");
    assert_eq!(interpreter.as_os_str().len(), 254);
}

#[test]
fn advance_jump_preempt_and_stop_reads_are_classified() {
    let stop = crate::protocol::StopId::new(1);
    let process_id = crate::ProcessId::new(1);
    let context = crate::ExecutionContext::Thread(crate::ThreadId::new(1));
    let frame = crate::StackFrameId::new(1);
    let spec = crate::BreakpointSpec::Address(crate::VirtualAddress::new(0x1000));

    let (reply, _) = tokio::sync::oneshot::channel();
    assert!(
        ControllerMessage::Request(Request::Control(ControlRequest::Advance {
            process_id,
            stop_id: stop,
            context,
            frame,
            spec: spec.clone(),
            scope: crate::protocol::ResumeScope::Process(process_id),
            exception: crate::ExceptionDisposition::Pass,
            reply,
        }))
        .preempts_inspection()
    );

    let (reply, _) = tokio::sync::oneshot::channel();
    assert!(
        ControllerMessage::Request(Request::Control(ControlRequest::Jump {
            process_id,
            stop_id: stop,
            context,
            spec,
            reply,
        }))
        .preempts_inspection()
    );

    let (reply, _) = tokio::sync::oneshot::channel();
    assert!(
        ControllerMessage::Request(Request::Inspect(InspectRequest::Tasks {
            stop_id: stop,
            from: None,
            limit: 16,
            program_only: false,
            reply,
        }))
        .reads_one_stop()
    );

    let (reply, _) = tokio::sync::oneshot::channel();
    assert!(
        ControllerMessage::Request(Request::Inspect(InspectRequest::StepTargets {
            stop_id: stop,
            context,
            reply,
        }))
        .reads_one_stop()
    );

    let (reply, _) = tokio::sync::oneshot::channel();
    assert!(
        ControllerMessage::Request(Request::Control(ControlRequest::ResolveWatchTarget {
            stop_id: stop,
            context,
            frame,
            expression: crate::Expression::parse("x").expect("expr"),
            reply,
        }))
        .reads_one_stop()
    );
}

#[test]
fn attached_process_threads_discovers_process_and_named_threads() {
    use std::sync::{Arc, Barrier};

    let ready = Arc::new(Barrier::new(2));
    let done = Arc::new(Barrier::new(2));
    let ready_thread = Arc::clone(&ready);
    let done_thread = Arc::clone(&done);
    let handle = std::thread::Builder::new()
        .name("uscope-attach-t".into())
        .spawn(move || {
            ready_thread.wait();
            done_thread.wait();
        })
        .expect("spawn named thread");

    ready.wait();
    let (proc_name, threads) = attached_process_threads(std::process::id());
    done.wait();
    handle.join().expect("join named thread");

    assert!(
        proc_name.as_deref().is_some_and(|n| !n.is_empty()),
        "expected non-empty process name, got {proc_name:?}"
    );
    assert!(
        threads
            .iter()
            .any(|(_, name)| name.as_deref() == Some("uscope-attach-t")),
        "expected thread named uscope-attach-t in {threads:?}"
    );
}

#[test]
fn copy_of_process_memory_proves_in_process_code_copy_across_platforms() {
    use crate::unwind::code_copies::Source;

    let mut original = vec![0_u8; 256];
    for (idx, byte) in original.iter_mut().enumerate() {
        *byte = u8::try_from((idx * 37 + 11) & 0xff).unwrap_or(0);
    }
    let copied = original.clone();
    let orig_addr = original.as_ptr() as u64;
    let start = copied.as_ptr() as u64;
    let end = start + copied.len() as u64;

    let image = crate::ModuleImage::new(
        PathBuf::from("test"),
        HOST_TARGET,
        crate::AddressRange {
            start: crate::ImageAddress::new(0x1000),
            end: crate::ImageAddress::new(0x2000),
        },
        crate::model::ModuleMetadata::default(),
    );
    let load_bias = crate::LoadBias::between(
        crate::ImageAddress::new(0x1000),
        crate::VirtualAddress::new(orig_addr),
    );
    let loaded = crate::LoadedModule {
        id: crate::ModuleId::new(1),
        image: crate::ModuleImageId::new(1),
        load_bias,
        window: None,
    };
    let sources = [Source {
        key: 42_u32,
        image: &image,
        loaded,
        stored: vec![(
            crate::ImageAddress::new(0x1000),
            crate::ImageAddress::new(0x1100),
        )],
    }];

    let proven = copy_of_process_memory(std::process::id(), &(start..end), &sources)
        .expect("prove live process code copy on host platform");
    assert_eq!(proven.source, 42);
    assert_eq!(proven.image_start, crate::ImageAddress::new(0x1000));
    assert_eq!(proven.length, 256);
    drop((original, copied));
}
