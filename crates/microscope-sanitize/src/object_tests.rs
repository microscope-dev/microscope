use microscope_capture::capture::fixture::CaptureFixture;
use microscope_capture::capture::records::{NONE, NoteKind, Syscall, SyscallNote, SyscallStat};
use microscope_capture::object::{
    ChunkData, ChunkRow, DEFAULT_ZSTD_LEVEL, DimensionRow, ObjectError, ObjectReader, TimeUnit,
    decode_tables,
};

use crate::chunk::encode_post;
use crate::{Builtin, HashKey, Sanitizer, decode_post_metadata, sanitize_chunk};

fn build_rich_capture() -> microscope_capture::capture::Capture {
    CaptureFixture::rich()
}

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
    assert!(
        crate::capture_is_clean_for_sanitizer(&decoded.capture, &policy),
        "already-sanitized capture must report clean"
    );
    assert!(
        !crate::capture_is_clean_for_sanitizer(&build_rich_capture(), &policy),
        "unsanitized capture must not report clean"
    );

    let post_sections = reader.part_sections(0, None).expect("post sections");
    let (meta_chunks, meta_dims) = decode_post_metadata(&post_sections).expect("meta decode");
    assert_eq!(meta_chunks.len(), 1);
    assert!(
        meta_dims
            .iter()
            .any(|d| d.name == "service.name" && d.value == "payments")
    );
}

#[test]
fn encode_post_rejects_compressed_tables_exceeding_decode_budget() {
    let mut f = CaptureFixture::empty();
    let proc_id = f.process(1, None, 1_000);
    let mut cap = f.finish();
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
fn darwin_bsd_syscall_paths_are_redacted_and_detected_unclean() {
    let sanitizer = Sanitizer::new(&Builtin::ALL, Vec::new(), HashKey::new(b"test-key"));
    let path_payload = b"/Users/alice/.ssh/id_rsa\0";

    let mut f = CaptureFixture::empty();
    f.process(42, Some("app"), 1_000);
    let thread_id = f.thread(42, 42, Some("main"), 1_000);

    let mut cap = f.finish();
    // Arg 0 (`path` in Darwin BSD `open` #5).
    let blob = CaptureFixture::syscall_blob(0, 0, path_payload);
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

    let redacted_chunk = sanitize_chunk(data, TimeUnit::Ns, &sanitizer);
    assert!(
        !redacted_chunk
            .data()
            .capture
            .syscall_blobs
            .windows(b"alice".len())
            .any(|w| w == b"alice"),
        "sanitize_chunk must redact /Users/alice in DarwinBsd open path"
    );
    assert!(
        crate::capture_is_clean_for_sanitizer(&redacted_chunk.data().capture, &sanitizer),
        "redacted Darwin BSD capture must report clean"
    );
}

#[test]
fn capture_is_clean_detects_dirty_syscall_notes_json_argv_and_debug_paths() {
    let sanitizer = Sanitizer::new(&Builtin::ALL, Vec::new(), HashKey::new(b"clean-edge-key"));

    // 1. Dirty syscall_notes blob payload.
    let mut f = CaptureFixture::empty();
    let proc_id = f.process(10, None, 1_000);
    let t = f.thread(10, 10, None, 1_000);
    let b = f.builder_mut();
    let text = b.string("note");
    b.syscall_note(
        SyscallNote {
            time: 1_100,
            value: 0,
            extra: 0,
            thread: t,
            process: proc_id,
            text,
            stack: NONE,
            blob: NONE,
            blob_len: 0,
            calls: 0,
            kind: NoteKind::Descriptor as u8,
            flags: 0,
        },
        b"AKIAIOSFODNN7EXAMPLE",
    );
    assert!(
        !crate::capture_is_clean_for_sanitizer(&f.finish(), &sanitizer),
        "dirty syscall_notes blob must fail cleanliness check"
    );

    // 2. Leading-whitespace JSON-array `arguments` setting.
    let mut f = CaptureFixture::empty();
    f.setting(
        "arguments",
        "  [\"/usr/bin/app\", \"--token=supersecret123\"]",
    );
    assert!(
        !crate::capture_is_clean_for_sanitizer(&f.finish(), &sanitizer),
        "dirty JSON-array arguments must fail cleanliness check"
    );

    // 3. Anchored `debug information ` / `image cache ` module-path setting keys.
    for key in [
        "debug information /home/alice/debug/app.dwp",
        "image cache /home/alice/.cache/microscope/img",
    ] {
        let mut f = CaptureFixture::empty();
        f.setting(key, "hit");
        assert!(
            !crate::capture_is_clean_for_sanitizer(&f.finish(), &sanitizer),
            "dirty `{key}` setting must fail cleanliness check"
        );
    }
}
