use microscope_capture::capture::CaptureBuilder;
use microscope_capture::capture::builder::LineInput;
use microscope_capture::capture::records::{
    AccountKind, CallOutcome, FrameKind, GapReason, Mapping, MarkerKind, NONE, NoteKind,
    OFF_CPU_BEGAN_UNSEEN, Syscall, SyscallErrno, SyscallNote, SyscallStat, UNSEEN, Zone,
};
use microscope_capture::object::{
    ChunkData, ChunkRow, DEFAULT_ZSTD_LEVEL, DimensionRow, ObjectError, ObjectKind, ObjectLevel,
    ObjectReader, ObjectWriter, PartKind, PartSpec, RawSection, Signal, TimeUnit, decode_tables,
    encode_tables,
};
use microscope_primitives::{Pid, Tid};

use crate::chunk::encode_post;
use crate::{
    Builtin, HashKey, Sanitizer, decode_post_metadata, re_sanitize_sections_verbatim,
    sanitize_chunk,
};

#[expect(
    clippy::too_many_lines,
    reason = "fixture populates every capture table"
)]
fn build_rich_capture() -> microscope_capture::capture::Capture {
    let mut b = CaptureBuilder::new();
    b.setting("start", "1000000000");
    b.setting("end", "1005000000");
    b.setting("arguments", "/usr/bin/demo --token=supersecret123");
    b.setting("weight", "nanoseconds");

    let module = b.module("/usr/bin/demo", Some("deadbeef"), [7; 16], 4096);
    let proc_id = b.process(Pid::new(42), 1_000_000_123);
    b.process_name(proc_id, "demo");
    let t1 = b.thread(Pid::new(42), Tid::new(42), 1_000_000_123);
    b.thread_name(t1, "main");
    let t2 = b.thread(Pid::new(42), Tid::new(43), 1_000_001_456);
    b.thread_name(t2, "worker");

    b.mapping(Mapping {
        process: proc_id,
        module,
        start: 0x40_0000,
        end: 0x40_4000,
        file_offset: 0,
        bias: 0x40_0000,
        time: 1_000_000_123,
    });

    let f1 = b.frame(FrameKind::Native, module, 0x100, 0);
    let f2 = b.frame(FrameKind::Native, module, 0x200, 0);
    b.symbolize(
        f1,
        module,
        &[LineInput {
            function: "hot_loop",
            file: Some("/home/alice/src/demo.c"),
            line: 12,
            column: 4,
            declared: Some(("/home/alice/src/demo.c", 10)),
            role: 0,
        }],
    );
    b.symbolize(
        f2,
        module,
        &[LineInput {
            function: "main",
            file: Some("/home/alice/src/demo.c"),
            line: 24,
            column: 1,
            declared: None,
            role: 0,
        }],
    );
    let stack = b.stack(&[f1, f2]);
    let task = b.task("tokio", 99, 1_000_002_000);
    b.describe_task(task, f2, Some("req=1"));

    b.sample(t1, 1_000_005_321, 20_000_000, stack, task);
    b.sample(t1, 1_000_025_789, 20_000_000, stack, NONE);
    b.sample(t2, 1_000_015_111, 20_000_000, stack, NONE);

    b.off_cpu(t1, 1_000_030_000, 5_000_432, true, OFF_CPU_BEGAN_UNSEEN);
    b.off_cpu(t1, 1_000_040_000, 2_500_000, false, 0);

    let site = b.site("handle_request", "/home/alice/src/demo.c", 30, module, 1);
    let zone_val = b.string("https://user:hunter2@db.internal/orders");
    b.zone(
        t1,
        Zone {
            start: 1_000_006_000,
            end: 1_000_020_000,
            site,
            flags: 0,
            value: zone_val,
        },
    );
    b.plot(t1, site, 1_000_010_000, 42.5);
    b.thread_marker(
        (t1, site),
        1_000_011_000,
        MarkerKind::Message,
        Some("Bearer tok_secret_abc1234567890"),
    );
    b.task_wait(task, 1_000_012_000, 1_000_000, stack, "poll");
    b.gap(1_000_050_000, 1_000_055_000, GapReason::Behind);
    b.count(AccountKind::KeptSamples as u32, 3);

    let mut read_blob = Vec::new();
    let payload = b"AKIAIOSFODNN7EXAMPLE secret payload";
    read_blob.extend_from_slice(&[1, 1, 0, 0]);
    read_blob.extend_from_slice(&0_u32.to_le_bytes());
    read_blob.extend_from_slice(&u32::try_from(payload.len()).expect("len").to_le_bytes());
    read_blob.extend_from_slice(payload);

    b.syscall(
        Syscall {
            entered: 1_000_006_100,
            exited: 1_000_006_950,
            ret: i64::try_from(payload.len()).expect("len"),
            args: [3, 0x7fff_0000_1000, 4096, 0, 0, 0],
            thread: t1,
            number: 0,
            stack,
            captures: NONE,
            captures_len: 0,
            abi: 0,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
        },
        &read_blob,
    );

    let mut ts_blob = Vec::new();
    let timespec = [1_u8, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0];
    ts_blob.extend_from_slice(&[0, 0, 0, 0]);
    ts_blob.extend_from_slice(&0_u32.to_le_bytes());
    ts_blob.extend_from_slice(&u32::try_from(timespec.len()).expect("len").to_le_bytes());
    ts_blob.extend_from_slice(&timespec);

    b.syscall(
        Syscall {
            entered: UNSEEN,
            exited: 1_000_008_200,
            ret: 0,
            args: [0x7fff_0000_2000, 0, 0, 0, 0, 0],
            thread: t2,
            number: 35,
            stack,
            captures: NONE,
            captures_len: 0,
            abi: 0,
            outcome: CallOutcome::Returned as u8,
            flags: 1,
        },
        &ts_blob,
    );

    let note_text = b.string("/tmp/secret?password=my_db_password");
    b.syscall_note(
        SyscallNote {
            time: 1_000_009_000,
            value: 3,
            extra: 0,
            thread: t1,
            process: proc_id,
            text: note_text,
            stack,
            blob: NONE,
            blob_len: 0,
            calls: 0,
            kind: NoteKind::Descriptor as u8,
            flags: 0,
        },
        b"note-bytes",
    );

    let mut log2_ns = [0_u64; microscope_syscalls::stats::BUCKETS];
    log2_ns[10] = 5;
    b.syscall_stat(
        SyscallStat {
            calls: 5,
            errors: 1,
            timed: 5,
            total_ns: 4500,
            min_ns: 500,
            max_ns: 1500,
            bytes: 128,
            log2_ns,
            process: proc_id,
            thread: t1,
            number: 0,
            errnos: 0,
            errno_count: 0,
            abi: 0,
        },
        &[SyscallErrno {
            count: 1,
            errno: 11,
        }],
    );

    b.finish()
}

#[expect(
    clippy::too_many_lines,
    reason = "verifies agent sanitization, verbatim server passthrough, and dirty fallback"
)]
#[test]
fn sanitize_chunk_scrubs_every_planted_secret_before_encoding() {
    let capture = build_rich_capture();
    let raw = ChunkData {
        capture,
        chunks: vec![ChunkRow {
            agent: 5,
            number: 1,
            start: 1_000_000_000,
            end: 1_005_000_000,
            sampled_ns: 5_000_000_000,
            preset: 1,
            time_unit: TimeUnit::Ns,
            policy: 0,
            rules: String::new(),
        }],
        dimensions: vec![
            DimensionRow {
                process: 0,
                name: "service.name".into(),
                value: "payments".into(),
            },
            DimensionRow {
                process: 0,
                name: "process.command_args".into(),
                value: "--api-key=secret_key_value_999".into(),
            },
        ],
        sanitizer_counts: Vec::new(),
    };

    let policy = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test-key"));
    let sanitized = sanitize_chunk(raw, TimeUnit::Ns, &policy);
    assert!(!sanitized.data().sanitizer_counts.is_empty());

    let post = encode_post(&[sanitized], 5, 1_005_000_000, DEFAULT_ZSTD_LEVEL).expect("post");
    let reader = ObjectReader::open(post.as_bytes()).expect("open post");
    let decoded = decode_tables(&reader.part_sections(0, None).expect("sections")).expect("decode");

    let all_strings = String::from_utf8_lossy(&decoded.capture.strings);
    let all_blobs = String::from_utf8_lossy(&decoded.capture.syscall_blobs);
    for secret in [
        "supersecret123",
        "hunter2",
        "tok_secret_abc1234567890",
        "AKIAIOSFODNN7EXAMPLE",
        "my_db_password",
        "secret_key_value_999",
    ] {
        assert!(!all_strings.contains(secret), "leaked {secret} in strings");
        assert!(!all_blobs.contains(secret), "leaked {secret} in blobs");
        assert!(
            !post
                .as_bytes()
                .windows(secret.len())
                .any(|w| w == secret.as_bytes()),
            "leaked {secret} in raw post bytes"
        );
    }

    assert!(
        decoded
            .dimensions
            .iter()
            .any(|d| d.name == "service.name" && d.value == "payments")
    );
    assert!(all_strings.contains("hot_loop"));

    let post_sections = reader.part_sections(0, None).expect("post sections");
    let (resan, verbatim) =
        re_sanitize_sections_verbatim(&post_sections, &policy, DEFAULT_ZSTD_LEVEL)
            .expect("re_sanitize clean");
    assert!(verbatim, "already-sanitized post should pass verbatim");
    assert_eq!(resan.len(), post_sections.len());
    for (got, want) in resan.iter().zip(&post_sections) {
        assert_eq!(got.kind, want.kind);
        assert_eq!(got.bytes, want.bytes);
    }

    let (meta_chunks, meta_dims) = decode_post_metadata(&post_sections).expect("meta decode");
    assert_eq!(meta_chunks.len(), 1);
    assert!(
        meta_dims
            .iter()
            .any(|d| d.name == "service.name" && d.value == "payments")
    );

    let dirty = ChunkData {
        capture: build_rich_capture(),
        chunks: decoded.chunks,
        dimensions: vec![DimensionRow {
            process: 0,
            name: "process.command_args".into(),
            value: "--token=unsanitized_secret_999".into(),
        }],
        sanitizer_counts: Vec::new(),
    };
    let dirty_sections = encode_tables(&dirty, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).expect("enc");
    let mut dirty_writer = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, 1, 5);
    dirty_writer
        .add_part(&PartSpec {
            org_id: 0,
            project_id: 0,
            starts_at: 1_000_000_000,
            ends_at: 1_005_000_000,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections: dirty_sections,
        })
        .expect("add");
    let (dirty_bytes, _) = dirty_writer.finish().expect("fin");
    let dirty_reader = ObjectReader::open(&dirty_bytes).expect("open dirty");
    let dirty_raw = dirty_reader.part_sections(0, None).expect("dirty raw");
    let (scrubbed_secs, verbatim_dirty) =
        re_sanitize_sections_verbatim(&dirty_raw, &policy, DEFAULT_ZSTD_LEVEL)
            .expect("re_sanitize dirty");
    assert!(!verbatim_dirty, "dirty post must trigger fallback scrub");
    let mut check_w = ObjectWriter::new(ObjectKind::WriteAhead, ObjectLevel::None, 1, 5);
    check_w
        .add_part(&PartSpec {
            org_id: 1,
            project_id: 2,
            starts_at: 1_000_000_000,
            ends_at: 1_005_000_000,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections: scrubbed_secs,
        })
        .expect("add wal");
    let (wal_bytes, _) = check_w.finish().expect("fin wal");
    let wal_reader = ObjectReader::open(&wal_bytes).expect("open wal");
    let scrubbed = decode_tables(&wal_reader.part_sections(0, Some(1)).expect("wal secs"))
        .expect("decode scrubbed");
    let scrubbed_strings = String::from_utf8_lossy(&scrubbed.capture.strings);
    assert!(!scrubbed_strings.contains("unsanitized_secret_999"));
    assert!(!scrubbed_strings.contains("supersecret123"));
}

#[test]
fn verbatim_resanitize_detects_secrets_in_syscall_capture_blobs() {
    let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test-key"));
    let secret_payload = b"Authorization: Bearer ghp_123456789012345678901234567890123456  ";
    assert_eq!(secret_payload.len() % 8, 0);

    let mut builder = CaptureBuilder::new();
    let proc_id = builder.process(Pid::new(10), 1_000);
    builder.process_name(proc_id, "app");
    let thread_id = builder.thread(Pid::new(10), Tid::new(10), 1_000);
    builder.thread_name(thread_id, "main");

    let mut cap = builder.finish();
    let mut blob = Vec::new();
    blob.extend_from_slice(&[1_u8, 0, 0, 0]);
    blob.extend_from_slice(&0_u32.to_le_bytes());
    blob.extend_from_slice(
        &u32::try_from(secret_payload.len())
            .expect("u32")
            .to_le_bytes(),
    );
    blob.extend_from_slice(secret_payload);
    let cap_len = u32::try_from(blob.len()).expect("u32");
    let ret_len = i64::try_from(secret_payload.len()).expect("i64");
    cap.syscall_blobs = blob;
    cap.syscalls.push(Syscall {
        entered: 1_100,
        exited: 1_200,
        ret: ret_len,
        args: [1, 0, secret_payload.len() as u64, 0, 0, 0],
        thread: thread_id,
        number: 1,
        stack: NONE,
        captures: 0,
        captures_len: cap_len,
        abi: 0,
        outcome: 0,
        flags: 0,
    });

    let data = ChunkData {
        capture: cap,
        chunks: vec![ChunkRow {
            agent: 1,
            number: 1,
            start: 1_000,
            end: 2_000,
            sampled_ns: 0,
            preset: 1,
            time_unit: TimeUnit::Ns,
            policy: 1,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };
    let encoded = encode_tables(&data, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
    let raw: Vec<RawSection<'_>> = encoded
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let (resanitized, verbatim) =
        re_sanitize_sections_verbatim(&raw, &sanitizer, DEFAULT_ZSTD_LEVEL).expect("resanitize");
    assert!(
        !verbatim,
        "secret in Words-coded syscall capture blob must trigger rewrite"
    );
    let raw_after: Vec<RawSection<'_>> = resanitized
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let decoded = decode_tables(&raw_after).expect("decode after rewrite");
    assert!(
        !decoded
            .capture
            .syscall_blobs
            .windows(b"ghp_12345678".len())
            .any(|w| w == b"ghp_12345678")
    );
}

#[test]
fn verbatim_resanitize_detects_secrets_in_syscall_note_blobs() {
    let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test-key"));
    let mut builder2 = CaptureBuilder::new();
    let proc2 = builder2.process(Pid::new(20), 1_000);
    builder2.process_name(proc2, "app2");
    let thread2 = builder2.thread(Pid::new(20), Tid::new(20), 1_000);
    builder2.thread_name(thread2, "main");
    let mut cap2 = builder2.finish();
    let note_secret = b"token=ghp_123456789012345678901234567890123456";
    cap2.syscall_blobs = note_secret.to_vec();
    cap2.syscall_notes.push(SyscallNote {
        time: 1_500,
        value: 0,
        extra: 0,
        thread: thread2,
        process: proc2,
        text: NONE,
        stack: NONE,
        blob: 0,
        blob_len: u32::try_from(note_secret.len()).expect("u32"),
        calls: 0,
        kind: 1,
        flags: 0,
    });
    let data2 = ChunkData {
        capture: cap2,
        chunks: vec![ChunkRow {
            agent: 1,
            number: 1,
            start: 1_000,
            end: 2_000,
            sampled_ns: 0,
            preset: 1,
            time_unit: TimeUnit::Ns,
            policy: 1,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };
    let encoded2 = encode_tables(&data2, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).expect("encode2");
    let raw2: Vec<RawSection<'_>> = encoded2
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let (resanitized2, verbatim2) =
        re_sanitize_sections_verbatim(&raw2, &sanitizer, DEFAULT_ZSTD_LEVEL).expect("resanitize2");
    assert!(
        !verbatim2,
        "secret in syscall note blob must trigger rewrite"
    );
    let raw_after2: Vec<RawSection<'_>> = resanitized2
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let decoded2 = decode_tables(&raw_after2).expect("decode2");
    assert!(
        !decoded2
            .capture
            .syscall_blobs
            .windows(b"ghp_12345678".len())
            .any(|w| w == b"ghp_12345678")
    );
}

#[test]
fn verbatim_resanitize_detects_leading_whitespace_json_argv() {
    let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test-key"));
    let mut builder = CaptureBuilder::new();
    builder.setting(
        "arguments",
        "  [\"/usr/bin/app\", \"--password\", \"hunter2\"]",
    );
    let _proc = builder.process(Pid::new(1), 1_000);
    let data = ChunkData {
        capture: builder.finish(),
        chunks: vec![ChunkRow {
            agent: 1,
            number: 1,
            start: 1_000,
            end: 2_000,
            sampled_ns: 0,
            preset: 0,
            time_unit: TimeUnit::Ns,
            policy: 1,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };
    let encoded = encode_tables(&data, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
    let raw: Vec<RawSection<'_>> = encoded
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let (resanitized, verbatim) =
        re_sanitize_sections_verbatim(&raw, &sanitizer, DEFAULT_ZSTD_LEVEL).expect("resanitize");
    assert!(
        !verbatim,
        "leading whitespace argv JSON must trigger rewrite"
    );
    let raw_after: Vec<RawSection<'_>> = resanitized
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let decoded = decode_tables(&raw_after).expect("decode");
    assert!(
        !decoded
            .capture
            .strings
            .windows(b"hunter2".len())
            .any(|w| w == b"hunter2")
    );
}

#[test]
fn encode_post_rejects_compressed_tables_exceeding_decode_budget() {
    let mut builder = CaptureBuilder::new();
    let proc_id = builder.process(Pid::new(1), 1_000);
    let mut cap = builder.finish();
    cap.syscall_stats.extend(std::iter::repeat_n(
        SyscallStat {
            calls: 1,
            errors: 0,
            timed: 0,
            total_ns: 0,
            min_ns: 0,
            max_ns: 0,
            bytes: 0,
            log2_ns: [0; microscope_syscalls::stats::BUCKETS],
            process: proc_id,
            thread: NONE,
            number: 1,
            errnos: 0,
            errno_count: 0,
            abi: 0,
        },
        700_000,
    ));
    let policy = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test-key"));
    let sanitized = sanitize_chunk(
        ChunkData {
            capture: cap,
            chunks: vec![ChunkRow {
                agent: 1,
                number: 1,
                start: 1_000,
                end: 2_000,
                sampled_ns: 0,
                preset: 0,
                time_unit: TimeUnit::Ns,
                policy: 1,
                rules: String::new(),
            }],
            dimensions: Vec::new(),
            sanitizer_counts: Vec::new(),
        },
        TimeUnit::Ns,
        &policy,
    );
    assert!(matches!(
        encode_post(&[sanitized], 1, 2_000, DEFAULT_ZSTD_LEVEL),
        Err(ObjectError::OverBudget)
    ));
}

#[test]
fn darwin_bsd_syscall_paths_are_redacted_across_chunk_and_verbatim_paths() {
    let sanitizer = Sanitizer::new(&Builtin::ALL, Vec::new(), HashKey::new(b"test-key"));
    let path_payload = b"/Users/alice/.ssh/id_rsa\0";

    let mut builder = CaptureBuilder::new();
    let proc_id = builder.process(Pid::new(42), 1_000);
    builder.process_name(proc_id, "app");
    let thread_id = builder.thread(Pid::new(42), Tid::new(42), 1_000);
    builder.thread_name(thread_id, "main");

    let mut cap = builder.finish();
    let mut blob = Vec::new();
    // Arg 0 (`path` in Darwin BSD `open` #5).
    blob.extend_from_slice(&[0_u8, 0, 0, 0]);
    blob.extend_from_slice(&0_u32.to_le_bytes());
    blob.extend_from_slice(
        &u32::try_from(path_payload.len())
            .expect("u32")
            .to_le_bytes(),
    );
    blob.extend_from_slice(path_payload);
    let cap_len = u32::try_from(blob.len()).expect("u32");
    cap.syscall_blobs = blob;
    cap.syscalls.push(Syscall {
        entered: 1_100,
        exited: 1_200,
        ret: 3,
        args: [0x1000, 0, 0, 0, 0, 0],
        thread: thread_id,
        number: 5, // Darwin BSD SYS_open
        stack: NONE,
        captures: 0,
        captures_len: cap_len,
        abi: microscope_syscalls::Abi::DarwinBsd.code(),
        outcome: 0,
        flags: 0,
    });

    assert!(
        !crate::capture_is_clean_for_sanitizer(&cap, &sanitizer),
        "Darwin BSD open(/Users/alice/...) must not appear clean to HomeDirectories"
    );

    let data = ChunkData {
        capture: cap,
        chunks: vec![ChunkRow {
            agent: 1,
            number: 1,
            start: 1_000,
            end: 2_000,
            sampled_ns: 0,
            preset: 1,
            time_unit: TimeUnit::Ns,
            policy: 1,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };

    let redacted_chunk = sanitize_chunk(data.clone(), TimeUnit::Ns, &sanitizer);
    assert!(
        !redacted_chunk
            .data()
            .capture
            .syscall_blobs
            .windows(b"alice".len())
            .any(|w| w == b"alice"),
        "sanitize_chunk must redact /Users/alice in DarwinBsd open path"
    );

    let encoded = encode_tables(&data, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
    let raw: Vec<RawSection<'_>> = encoded
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let (resanitized, verbatim) =
        re_sanitize_sections_verbatim(&raw, &sanitizer, DEFAULT_ZSTD_LEVEL).expect("resanitize");
    assert!(
        !verbatim,
        "verbatim re-sanitization must rewrite DarwinBsd open path"
    );
    let raw_after: Vec<RawSection<'_>> = resanitized
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let decoded = decode_tables(&raw_after).expect("decode");
    assert!(
        !decoded
            .capture
            .syscall_blobs
            .windows(b"alice".len())
            .any(|w| w == b"alice"),
        "re_sanitize_sections_verbatim must redact /Users/alice in DarwinBsd open path"
    );
}
