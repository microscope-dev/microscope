use super::*;

#[test]
fn a_share_becomes_the_threshold_a_random_u32_must_fall_below() {
    assert_eq!(threshold(1.0), 0, "zero keeps every sample");
    assert_eq!(threshold(0.5), 1 << 31);
    assert_eq!(threshold(0.25), 1 << 30);
    assert_eq!(threshold(1.0 - 1e-12), u32::MAX);
    assert_eq!(threshold(1e-12), 1);
}

#[test]
fn kernel_syscalls_use_the_captured_number_and_abi_or_remain_unknown() {
    use crate::syscalls::{Abi, SyscallId};
    let bytes = |syscall, abi| {
        let mut bytes = record(&[], 3, 0);
        bytes.truncate(40);
        bytes.extend_from_slice(
            RawKernelSample {
                syscall,
                abi,
                reserved: 0,
            }
            .as_bytes(),
        );
        bytes
    };
    for (number, abi, expected) in [
        (0, 0, Some(SyscallId::new(Abi::X86_64, 0))),
        (3, 1, Some(SyscallId::new(Abi::X86_32, 3))),
        (1 << 30, 2, Some(SyscallId::new(Abi::X32, 0))),
        (u64::MAX, 0, None),
        (0, 3, None),
    ] {
        let data = bytes(number, abi);
        assert_eq!(kernel_syscall(&data), expected);
        assert!(decode(&data).is_ok(), "trailer changed the Python record");
        if let Some(call) = expected {
            assert_eq!(call.name(), Some("read"));
        }
    }
    assert_eq!(kernel_syscall(&record(&[], 3, 0)), None);
    assert_eq!(kernel_syscall(&bytes(0, 0)[..55]), None);
    let mut data = bytes(0, 0);
    data[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(kernel_syscall(&data), None);
    let mut javascript = v8_record(0, 0);
    javascript.extend_from_slice(
        RawKernelSample {
            syscall: 0,
            abi: 0,
            reserved: 0,
        }
        .as_bytes(),
    );
    assert_eq!(
        kernel_syscall(&javascript).and_then(SyscallId::name),
        Some("read")
    );
    assert!(
        decode_v8(&javascript).is_ok(),
        "trailer changed the V8 record"
    );
    let mut go = go_record(&[0x1000, 0x2000], 0);
    go.extend_from_slice(
        RawKernelSample {
            syscall: 0,
            abi: 0,
            reserved: 0,
        }
        .as_bytes(),
    );
    assert_eq!(kernel_syscall(&go).and_then(SyscallId::name), Some("read"));
    assert!(decode_go(&go).is_ok(), "trailer changed the Go record");
}

fn go_record(pcs: &[u64], end: u8) -> Vec<u8> {
    let size = size_of::<RawGoStackRecord>() + size_of_val(pcs);
    let header = RawGoStackRecord {
        header: RawRecord {
            kind: RECORD_GO_STACK,
            size: u32::try_from(size).expect("small"),
            tid: 12,
            tgid: 10,
        },
        sched_pc: 0x0040_1000,
        sp_ret: 0x0040_2000,
        frames: u32::try_from(pcs.len()).expect("few"),
        end,
        pad: [0; 3],
    };
    let mut bytes = header.as_bytes().to_vec();
    bytes.extend_from_slice(pcs.as_bytes());
    bytes
}

#[test]
fn go_records_decode_their_frames_and_reject_disagreement() {
    let pcs = [0x0040_3000_u64, 0x0040_4000];
    let bytes = go_record(&pcs, 0);
    let stack = decode_go(&bytes).expect("valid Go record");
    assert_eq!(stack.sched_pc, 0x0040_1000);
    assert_eq!(stack.sp_ret, 0x0040_2000);
    assert_eq!(stack.end, GoEnd::Complete);
    assert_eq!(stack.pcs, &pcs);

    let empty = go_record(&[], 2);
    let stack = decode_go(&empty).expect("empty Go record");
    assert_eq!((stack.end, stack.pcs.len()), (GoEnd::Unreadable, 0));

    assert_eq!(decode_go(&go_record(&pcs, 3)).err(), Some(Malformed));
    assert_eq!(decode_go(&bytes[..bytes.len() - 4]).err(), Some(Malformed));
    let mut lying = bytes.clone();
    lying[32..36].copy_from_slice(&3_u32.to_le_bytes());
    assert_eq!(decode_go(&lying).err(), Some(Malformed));
    let mut other = bytes;
    other[0..4].copy_from_slice(&RECORD_PY_STACK.to_le_bytes());
    assert_eq!(decode_go(&other).err(), Some(Malformed));
}

#[test]
fn kernel_key_namespace_proof_rejects_other_namespace_types_and_ordinary_files() {
    let pid = std::fs::File::open("/proc/self/ns/pid").unwrap();
    let initial = std::fs::read_link("/proc/self/ns/pid").unwrap()
        == std::path::Path::new("pid:[4026531836]");
    assert_eq!(initial_pid_namespace(&pid).unwrap(), initial);
    let user = std::fs::File::open("/proc/self/ns/user").unwrap();
    assert!(!initial_pid_namespace(&user).unwrap());
    let ordinary =
        std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml")).unwrap();
    assert!(!initial_pid_namespace(&ordinary).unwrap());
}

#[allow(clippy::too_many_lines, reason = "one row per record")]
#[test]
fn records_h_and_the_sampler_agree_field_for_field() {
    crate::backend::linux::bpf::assert_mirrors!(
        OBJECT,
        (RawRecord, "record", [kind, size, tid, tgid]),
        (
            RawKernelSample,
            "kernel_sample_record",
            [syscall, abi, reserved]
        ),
        (
            RawPyLayout,
            "py_layout",
            [
                thread_native_id,
                thread_current_frame,
                cframe_current_frame,
                thread_base_frame,
                thread_running_task,
                thread_holds_gil,
                thread_gil_requested,
                thread_interp,
                interp_ceval_gil,
                gil_locked,
                gil_holder,
                gil_enabled,
                frame_executable,
                frame_previous,
                frame_instruction,
                frame_owner,
                frame_tlbc_index,
                code_qualname,
                code_firstlineno,
                code_linetable,
                code_code_adaptive,
                code_tlbc,
                code_array_size,
                code_array_entries,
                stack_refs,
                owner_entry,
                runtime_interpreters_head,
                interp_next,
                interp_threads_head,
                thread_next,
                frame_function,
                pad,
                runtime,
                ns_dev,
                ns_ino,
            ]
        ),
        (RawPyThread, "py_thread", [state, native]),
        (
            RawPyFrame,
            "py_frame",
            [
                code, qualname, linetable, function, offset, first_line, owner, pad
            ]
        ),
        (
            RawPyStackRecord,
            "py_stack_record",
            [header, state, running_task, frames, end, gil, pad]
        ),
        (
            RawV8Layout,
            "v8_layout",
            [
                fp_function,
                fp_marker,
                fp_bytecode_array,
                fp_bytecode_offset,
                heap_object_tag_mask,
                heap_object_tag,
                smi_tag_mask,
                smi_tag,
                object_map,
                map_instance_type,
                first_function_type,
                last_function_type,
                shared_type,
                script_type,
                function_shared,
                shared_script,
                shared_literal_id,
                script_id,
                isolate_place,
                isolate_pad,
                isolate_offset,
                isolate_slot,
            ]
        ),
        (
            RawV8Frame,
            "v8_frame",
            [
                fp,
                pc,
                function,
                shared,
                script,
                script_id,
                bytecode,
                bytecode_offset,
                literal_id,
                at_instruction
            ]
        ),
        (
            RawV8StackRecord,
            "v8_stack_record",
            [header, frames, end, isolate_read, pad, isolate]
        ),
        (
            RawGoLayout,
            "go_layout",
            [
                g_m, g_stack_lo, g_stack_hi, sched_sp, sched_pc, sched_bp, m_g0, m_gsignal, m_curg,
                tls_place, tls_offset, tls_slot,
            ]
        ),
        (
            RawGoStackRecord,
            "go_stack_record",
            [header, sched_pc, sp_ret, frames, end, pad]
        ),
        (
            RawShareConfig,
            "share_config",
            [threshold, boundary, guard, enabled, pad]
        ),
    );
}

#[test]
fn sampler_bpf_object_obeys_static_safety_invariants() {
    crate::backend::linux::bpf::assert_object_safe("sampler.bpf.o", OBJECT);
}

fn v8_record(isolate_read: u8, isolate: u64) -> Vec<u8> {
    let header = RawV8StackRecord {
        header: RawRecord {
            kind: RECORD_V8_STACK,
            size: u32::try_from(size_of::<RawV8StackRecord>()).expect("small"),
            tid: 12,
            tgid: 10,
        },
        frames: 0,
        end: 0,
        isolate_read,
        pad: [0; 2],
        isolate,
    };
    header.as_bytes().to_vec()
}

#[test]
fn a_v8_record_says_what_it_read_of_its_threads_isolate() {
    let isolate = |read, address| decode_v8(&v8_record(read, address)).map(|stack| stack.isolate);
    assert_eq!(isolate(0, 0), Ok(V8Isolate::NotRead));
    assert_eq!(isolate(1, 0x1234_0000), Ok(V8Isolate::Read(0x1234_0000)));
    assert_eq!(isolate(1, 0), Ok(V8Isolate::Read(0)));
    assert_eq!(isolate(2, 0), Ok(V8Isolate::Unreadable));
    assert_eq!(isolate(3, 0), Err(Malformed));
}

#[test]
fn the_isolate_is_placed_by_its_offset_or_its_slot() {
    use zerocopy::FromZeros as _;
    let unplaced = RawV8Layout::new_zeroed();
    let mut layout = unplaced;
    assert_eq!(
        layout.place_isolate(
            crate::ThreadLocal::Offset(-0x40),
            crate::LoadBias::new(0x1000)
        ),
        Ok(())
    );
    assert_eq!(
        (layout.isolate_place, layout.isolate_offset),
        (V8_ISOLATE_OFFSET, -0x40)
    );
    let mut layout = unplaced;
    assert_eq!(
        layout.place_isolate(
            crate::ThreadLocal::Slot(crate::ImageAddress::new(0x2000)),
            crate::LoadBias::new(0x5000_0000)
        ),
        Ok(())
    );
    assert_eq!(
        (layout.isolate_place, layout.isolate_slot),
        (V8_ISOLATE_SLOT, 0x5000_2000)
    );
    let mut layout = unplaced;
    assert!(
        layout
            .place_isolate(crate::ThreadLocal::Dynamic(0x170), crate::LoadBias::new(0))
            .is_err()
    );
    assert_eq!(layout, unplaced);
}

fn record(frames: &[RawPyFrame], end: u8, gil: u8) -> Vec<u8> {
    let size = size_of::<RawPyStackRecord>() + size_of_val(frames);
    let header = RawPyStackRecord {
        header: RawRecord {
            kind: RECORD_PY_STACK,
            size: u32::try_from(size).expect("small"),
            tid: 12,
            tgid: 10,
        },
        state: 0x5000,
        running_task: 0,
        frames: u32::try_from(frames.len()).expect("few"),
        end,
        gil,
        pad: 0,
    };

    let mut bytes = header.as_bytes().to_vec();
    bytes.extend_from_slice(frames.as_bytes());

    bytes.extend_from_slice(&[0; 4]);
    bytes
}

#[test]
fn records_decode_with_their_frames_and_reject_what_disagrees() {
    let frame = |code| RawPyFrame {
        code,
        qualname: code + 8,
        linetable: code + 16,
        function: code + 24,
        offset: 6,
        first_line: 3,
        owner: 0,
        pad: 0,
    };

    let frames = [frame(0x100), frame(0x200)];
    let bytes = record(&frames, 0, 1);
    let stack = decode(&bytes).expect("a record");
    assert_eq!((stack.end, stack.gil), (StackEnd::Complete, Gil::Held));
    assert_eq!(stack.running_task, None);
    assert_eq!(stack.frames, &frames);

    let empty = record(&[], 4, 0);
    let stack = decode(&empty).expect("a record");
    assert_eq!((stack.end, stack.frames.len()), (StackEnd::NoThread, 0));

    assert_eq!(decode(&record(&frames, 7, 0)).err(), Some(Malformed));
    assert_eq!(decode(&record(&frames, 0, 5)).err(), Some(Malformed));
    assert_eq!(decode(&bytes[..bytes.len() - 40]).err(), Some(Malformed));
    let mut lying = bytes.clone();
    lying[32..36].copy_from_slice(&3_u32.to_le_bytes());
    assert_eq!(decode(&lying).err(), Some(Malformed));
    let mut other = bytes;
    other[0..4].copy_from_slice(&8_u32.to_le_bytes());
    assert_eq!(decode(&other).err(), Some(Malformed));
}

#[test]
fn each_versions_layout_gives_the_walker_its_fields() {
    let of = |name: &str| {
        let layout =
            microscope_lang_python::generated_python_layout(name).expect("a generated layout");
        super::layout(&layout).expect("every field the walker needs")
    };

    let old = of("3.12");
    assert_ne!(old.cframe_current_frame, ABSENT);
    assert_eq!(old.thread_base_frame, ABSENT);
    assert_eq!(old.stack_refs, 0);
    assert_eq!(old.thread_holds_gil, ABSENT);
    assert_ne!(old.gil_locked, ABSENT);
    assert_ne!(old.gil_holder, ABSENT);

    let free = of("3.14t");
    assert_ne!(free.frame_tlbc_index, ABSENT);
    assert_ne!(free.code_tlbc, ABSENT);
    assert_ne!(free.gil_enabled, ABSENT);
    assert_eq!(free.stack_refs, 1);
    assert_ne!(free.thread_running_task, ABSENT);

    let new = of("3.15");
    assert_eq!(new.cframe_current_frame, ABSENT);
    assert_ne!(new.thread_base_frame, ABSENT);
    assert_ne!(new.thread_holds_gil, ABSENT);
    assert_ne!(new.thread_gil_requested, ABSENT);
    assert_eq!(new.frame_tlbc_index, ABSENT);
}
