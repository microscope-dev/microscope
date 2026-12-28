use super::*;
use crate::process_atlas::sampler_wire::{go_stacks, is_moment};

#[test]
fn a_share_becomes_the_threshold_a_random_u32_must_fall_below() {
    assert_eq!(threshold(1.0), 0, "zero keeps every sample");
    assert_eq!(threshold(0.5), 1 << 31);
    assert_eq!(threshold(0.25), 1 << 30);
    assert_eq!(threshold(1.0 - 1e-12), u32::MAX);
    assert_eq!(threshold(1e-12), 1);
}

fn moment_record(syscall: u64, abi: u32, known: u32, stack: &[u8]) -> Vec<u8> {
    let size = size_of::<RawMomentRecord>() + stack.len();
    let header = RawMomentRecord {
        header: RawRecord {
            kind: RECORD_MOMENT,
            size: u32::try_from(size).expect("small"),
            tid: 12,
            tgid: 10,
        },
        syscall,
        abi,
        known,
        regs: std::array::from_fn(|register| register as u64),
        asked: 4096,
        copied: u32::try_from(stack.len()).expect("small"),
    };
    let mut bytes = header.as_bytes().to_vec();
    bytes.extend_from_slice(stack);
    bytes
}

#[test]
fn an_interrupted_system_call_is_named_by_its_number_and_abi_or_unknown() {
    use crate::syscalls::{Abi, SyscallId};
    for (number, abi, expected) in [
        (0, 0, Some(SyscallId::new(Abi::X86_64, 0))),
        (3, 1, Some(SyscallId::new(Abi::X86_32, 3))),
        (1 << 30, 2, Some(SyscallId::new(Abi::X32, 0))),
        (u64::MAX, 0, None),
        (0, 3, None),
    ] {
        let record = moment_record(number, abi, 1, &[]);
        let call = decode_moment(&record).expect("a record").syscall;
        assert_eq!(call, expected);
        assert!(call.is_none_or(|call| call.name() == Some("read")));
    }
    assert_eq!(
        decode_moment(&moment_record(0, 4, 1, &[])).err(),
        Some(Malformed)
    );
}

#[test]
fn an_moment_record_holds_registers_and_a_stack_or_says_it_has_none() {
    let record = moment_record(0, 0, 1, &[7; 24]);
    assert!(is_moment(&record) && !is_go(&record) && !is_v8(&record));

    // perf leaves the record after a four-byte size, so at no alignment of its own.
    let shifted = [&[0; 4], record.as_slice(), &[0; 4]].concat();
    for bytes in [record.as_slice(), &shifted[4..]] {
        let read = decode_moment(bytes).expect("a record");
        assert_eq!(read.stack, [7; 24]);
        assert_eq!(read.registers.map(|registers| registers[16]), Some(16));
    }

    let unsaved = moment_record(0, 0, 0, &[]);
    let read = decode_moment(&unsaved).expect("a record");
    assert_eq!((read.registers, read.stack.len()), (None, 0));

    assert_eq!(
        decode_moment(&record[..record.len() - 1]).err(),
        Some(Malformed)
    );
    let mut lying = record;
    lying[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decode_moment(&lying).err(), Some(Malformed));
}

#[test]
fn shortening_a_moment_keeps_the_top_of_its_stack_and_says_how_much_was_wanted() {
    let stack: Vec<u8> = (0..64).collect();
    let record = moment_record(0, 0, 1, &stack);
    let whole = decode_moment(&record).expect("a record");
    let mut out = vec![9];
    assert!(shorten_moment(&record, 16, &mut out));
    let short = decode_moment(&out[1..]).expect("a record");
    assert_eq!((short.stack, short.asked), (&stack[..16], 16));
    assert_eq!(short.registers, whole.registers);

    // One that asked for no more is left alone, as is another kind of record.
    let shortened = out.split_off(1);
    for other in [shortened, go_record(&[]).as_bytes().to_vec(), vec![1, 2]] {
        assert!(!shorten_moment(&other, 16, &mut out));
    }
    assert_eq!(out, [9]);
}

const GOROUTINE: std::ops::Range<u64> = 0xc000_0000..0xc000_1000;

fn go_record(stack: &[u64]) -> RawGoStackRecord {
    let size = size_of::<RawGoStackRecord>() + size_of_val(stack);
    RawGoStackRecord {
        header: RawRecord {
            kind: RECORD_GO_STACK,
            size: u32::try_from(size).expect("small"),
            tid: 12,
            tgid: 10,
        },
        g: 0x10,
        g0: 0x10,
        g0_lo: 0x7000_0000,
        g0_hi: 0x7000_8000,
        g0_sp: 0x7000_7f00,
        vdso_sp: 0,
        curg: 0x20,
        lo: GOROUTINE.start,
        hi: GOROUTINE.end,
        sched_sp: GOROUTINE.end - size_of_val(stack) as u64,
        sched_pc: 0x0040_1000,
        sched_bp: 0,
        sched_lr: 0,
        copied_from: GOROUTINE.end - size_of_val(stack) as u64,
        copied: u32::try_from(size_of_val(stack)).expect("small"),
        read: 1,
    }
}

#[test]
fn a_go_record_reads_only_the_part_of_the_goroutines_stack_it_copied() {
    use crate::unwind::sample::OtherStacks as _;

    let stack = [0x0040_3000_u64, 0x0040_4000];
    let record = go_record(&stack);
    let mut bytes = record.as_bytes().to_vec();
    bytes.extend_from_slice(stack.as_bytes());
    let go = go_stacks(Some(&bytes)).expect("a record");
    let read = |address| go.read_u64(crate::VirtualAddress::new(address));
    assert_eq!(read(GOROUTINE.end - 16), Some(stack[0]));
    assert_eq!(read(GOROUTINE.end - 8), Some(stack[1]));
    for outside in [
        0,
        GOROUTINE.end - 24,
        GOROUTINE.end - 4,
        GOROUTINE.end,
        u64::MAX,
    ] {
        assert_eq!(read(outside), None, "{outside:#x}");
    }

    let unread = RawGoStackRecord { read: 0, ..record };
    let mut other = unread.as_bytes().to_vec();
    other.extend_from_slice(stack.as_bytes());
    assert!(decode_go(&other).is_ok() && go_stacks(Some(&other)).is_none());
    assert_eq!(decode_go(&bytes[..bytes.len() - 4]).err(), Some(Malformed));
    bytes[0..4].copy_from_slice(&RECORD_PY_STACK.to_le_bytes());
    assert_eq!(decode_go(&bytes).err(), Some(Malformed));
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
            RawMomentRecord,
            "moment_record",
            [header, syscall, abi, known, regs, asked, copied]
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
                g_m, g_stack_lo, g_stack_hi, sched_sp, sched_pc, sched_bp, sched_lr, m_g0, m_curg,
                m_vdso_sp, tls_place, pad, tls_offset, tls_slot,
            ]
        ),
        (
            RawGoStackRecord,
            "go_stack_record",
            [
                header,
                g,
                g0,
                g0_lo,
                g0_hi,
                g0_sp,
                vdso_sp,
                curg,
                lo,
                hi,
                sched_sp,
                sched_pc,
                sched_bp,
                sched_lr,
                copied_from,
                copied,
                read
            ]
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

#[test]
fn wire_constants_match_bpf_headers() {
    use crate::process_atlas::sampler_wire as w;

    let headers = concat!(
        include_str!("records.h"),
        "\n",
        include_str!("python.bpf.h"),
        "\n",
        include_str!("v8.bpf.h"),
        "\n",
        include_str!("go.bpf.h"),
    );

    let find_c_value = |name: &str| -> u64 {
        for raw_line in headers.lines() {
            let line = raw_line.trim();
            if let Some(rest) = line.strip_prefix("#define ")
                && let Some(after) = rest.strip_prefix(name)
                && after.starts_with(char::is_whitespace)
            {
                let token = after.split_whitespace().next().unwrap();
                return token.strip_prefix("0x").map_or_else(
                    || token.parse().unwrap(),
                    |hex| u64::from_str_radix(hex, 16).unwrap(),
                );
            }
            if let Some(after) = line.strip_prefix(name)
                && let Some(rhs) = after.trim_start().strip_prefix('=')
            {
                let token = rhs.trim().trim_end_matches(',').trim();
                return token.parse().unwrap();
            }
        }
        panic!("constant `{name}` not found in BPF headers");
    };

    let expected: &[(&str, u64)] = &[
        ("RECORD_PY_STACK", u64::from(w::RECORD_PY_STACK)),
        ("RECORD_V8_STACK", u64::from(w::RECORD_V8_STACK)),
        ("RECORD_GO_STACK", u64::from(w::RECORD_GO_STACK)),
        ("RECORD_MOMENT", u64::from(w::RECORD_MOMENT)),
        ("PY_ABSENT", u64::from(w::ABSENT)),
        ("PY_FRAMES", w::PY_FRAMES as u64),
        ("PY_SEARCH", w::PY_SEARCH as u64),
        ("PY_END_COMPLETE", u64::from(w::PY_END_COMPLETE)),
        ("PY_END_BOUNDED", u64::from(w::PY_END_BOUNDED)),
        ("PY_END_UNREADABLE", u64::from(w::PY_END_UNREADABLE)),
        ("PY_END_NO_LAYOUT", u64::from(w::PY_END_NO_LAYOUT)),
        ("PY_END_NO_THREAD", u64::from(w::PY_END_NO_THREAD)),
        ("PY_END_STALE", u64::from(w::PY_END_STALE)),
        ("PY_END_BEFORE_BASE", u64::from(w::PY_END_BEFORE_BASE)),
        ("PY_GIL_UNKNOWN", u64::from(w::PY_GIL_UNKNOWN)),
        ("PY_GIL_HELD", u64::from(w::PY_GIL_HELD)),
        ("PY_GIL_WAITING", u64::from(w::PY_GIL_WAITING)),
        ("PY_GIL_RELEASED", u64::from(w::PY_GIL_RELEASED)),
        ("PY_GIL_OFF", u64::from(w::PY_GIL_OFF)),
        ("V8_FRAMES", w::V8_FRAMES as u64),
        ("V8_STEPS", w::V8_STEPS as u64),
        ("V8_END_COMPLETE", u64::from(w::V8_END_COMPLETE)),
        ("V8_END_BOUNDED", u64::from(w::V8_END_BOUNDED)),
        ("V8_END_UNREADABLE", u64::from(w::V8_END_UNREADABLE)),
        ("V8_END_NO_LAYOUT", u64::from(w::V8_END_NO_LAYOUT)),
        ("V8_ISOLATE_UNPLACED", u64::from(w::V8_ISOLATE_UNPLACED)),
        ("V8_ISOLATE_OFFSET", u64::from(w::V8_ISOLATE_OFFSET)),
        ("V8_ISOLATE_SLOT", u64::from(w::V8_ISOLATE_SLOT)),
        ("V8_ISOLATE_NOT_READ", u64::from(w::V8_ISOLATE_NOT_READ)),
        ("V8_ISOLATE_READ", u64::from(w::V8_ISOLATE_READ)),
        ("V8_ISOLATE_UNREADABLE", u64::from(w::V8_ISOLATE_UNREADABLE)),
        ("GO_TLS_UNPLACED", u64::from(w::GO_TLS_UNPLACED)),
        ("GO_TLS_OFFSET", u64::from(w::GO_TLS_OFFSET)),
        ("GO_TLS_SLOT", u64::from(w::GO_TLS_SLOT)),
        ("GO_VDSO_FRAME", w::GO_VDSO_FRAME),
    ];

    for &(name, rust_val) in expected {
        assert_eq!(
            find_c_value(name),
            rust_val,
            "BPF header constant `{name}` drifted from sampler_wire.rs"
        );
    }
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

#[test]
fn sampler_bpf_verifies_with_and_without_loop_helper() {
    if unwalkable().is_some() {
        return;
    }
    for use_loop_helper in [0_u32, 1_u32] {
        let mut ebpf =
            object_with_loop_helper(32 << 10, use_loop_helper).expect("load sampler BPF object");
        let program = loaded_program(&mut ebpf).unwrap_or_else(|err| {
            panic!("verify sampler with loop_helper={use_loop_helper}: {err}")
        });
        let fd = program.fd().expect("program fd");
        let insns = crate::backend::syscall_engines::bpf::fdinfo(fd.as_fd(), "verified_insns:")
            .expect("verified_insns in fdinfo");
        assert!(
            insns > 0 && insns < 1_000_000,
            "loop_helper={use_loop_helper} verified_insns={insns}"
        );
    }
}
