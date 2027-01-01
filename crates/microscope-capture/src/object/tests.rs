use proptest::prelude::*;

use crate::capture::fixture::CaptureFixture;
use crate::capture::records::{CallOutcome, FrameKind, NONE, Syscall};

use super::codec::{
    Coding, DecodeBudget, SectionReader, SectionWriter, WHOLE_SECTION_GROUP, decode_binned_2b,
    decode_bp_tree, decode_dict_u64, decode_nonzero_u64, decode_sparse_histograms, decode_varints,
    decode_words, delta_by_key_decode_u64, delta_by_key_encode_u64, delta_decode_i64,
    delta_decode_u64, delta_encode_i64, delta_encode_u64, encode_binned_2b, encode_bp_tree,
    encode_dict_u64, encode_nonzero_u64, encode_sparse_histograms, encode_varints, encode_words,
    forest_to_dfs, relative_decode_i64, relative_encode_i64, zigzag_decode, zigzag_encode,
};
use super::{
    ChunkData, ChunkRow, DEFAULT_PAGE_ROWS, DEFAULT_ZSTD_LEVEL, DimensionRow, OBJECT_HEADER_LEN,
    ObjectError, ObjectKind, ObjectLevel, ObjectReader, ObjectWriter, PartKind, PartSpec,
    SECTION_CHECKSUM_LEN, SanitizerCountRow, SectionKind, SectionMeta, Signal, TRAILER_LEN,
    TimeUnit, decode_flame_tables, decode_section_index, decode_tables, encode_section_index,
    encode_tables, merge_chunks, part_list_checksum, round_capture_times, shift_capture_times,
    verify_section_slice,
};

fn build_rich_capture() -> crate::capture::Capture {
    CaptureFixture::rich()
}

#[test]
fn rich_capture_round_trips_losslessly_at_1ns() {
    let capture = build_rich_capture();
    let data = ChunkData {
        capture: capture.clone(),
        chunks: vec![ChunkRow {
            agent: 77,
            number: 1,
            start: 1_000_000_000,
            end: 1_005_000_000,
            sampled_ns: 4_800_000_000,
            preset: 0,
            time_unit: TimeUnit::Ns,
            policy: 1,
            rules: "secrets in arguments".into(),
        }],
        dimensions: vec![
            DimensionRow {
                process: 0,
                name: "service.name".into(),
                value: "demo-svc".into(),
            },
            DimensionRow {
                process: 0,
                name: "microscope.project".into(),
                value: "demo-proj".into(),
            },
        ],
        sanitizer_counts: vec![SanitizerCountRow {
            rule: "token shapes".into(),
            field: 7,
            fired: 2,
        }],
    };

    let sections = encode_tables(&data, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 99).expect("encode");
    let mut writer = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, 1_005_000_000, 77);
    writer
        .add_part(&PartSpec {
            org_id: 42,
            project_id: 7,
            starts_at: 1_000_000_000,
            ends_at: 1_005_000_000,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections,
        })
        .expect("add part");
    let (bytes, metas) = writer.finish().expect("finish");
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].org_id, 42);
    assert_eq!(metas[0].project_id, 7);

    if let Some(path) = std::env::var_os("WRITE_CHUNK_FUZZ_SEED") {
        std::fs::write(path, &bytes).expect("write chunk fuzz seed");
    }

    let reader = ObjectReader::open(&bytes).expect("open");
    assert_eq!(reader.kind, ObjectKind::Post);
    assert_eq!(reader.writer, 77);
    let raw_sections = reader.part_sections(0, Some(42)).expect("part sections");
    let decoded = decode_tables(&raw_sections).expect("decode");

    assert_eq!(decoded.chunks, data.chunks);
    assert_eq!(decoded.dimensions, data.dimensions);
    assert_eq!(decoded.sanitizer_counts, data.sanitizer_counts);
    assert_eq!(decoded.capture.processes, capture.processes);
    assert_eq!(decoded.capture.threads, capture.threads);
    assert_eq!(decoded.capture.modules, capture.modules);
    assert_eq!(decoded.capture.mappings, capture.mappings);
    assert_eq!(decoded.capture.frames, capture.frames);
    assert_eq!(decoded.capture.stacks, capture.stacks);
    assert_eq!(decoded.capture.samples, capture.samples);
    assert_eq!(decoded.capture.sample_ranges, capture.sample_ranges);
    assert_eq!(decoded.capture.frame_symbols, capture.frame_symbols);
    assert_eq!(decoded.capture.lines, capture.lines);
    assert_eq!(decoded.capture.functions, capture.functions);
    assert_eq!(decoded.capture.accounting, capture.accounting);
    assert_eq!(decoded.capture.off_cpu, capture.off_cpu);
    assert_eq!(decoded.capture.off_cpu_ranges, capture.off_cpu_ranges);
    assert_eq!(decoded.capture.sites, capture.sites);
    assert_eq!(decoded.capture.zones, capture.zones);
    assert_eq!(decoded.capture.zone_ranges, capture.zone_ranges);
    assert_eq!(decoded.capture.plots, capture.plots);
    assert_eq!(decoded.capture.markers, capture.markers);
    assert_eq!(decoded.capture.tasks, capture.tasks);
    assert_eq!(decoded.capture.task_waits, capture.task_waits);
    assert_eq!(decoded.capture.gaps, capture.gaps);
    assert_eq!(decoded.capture.syscalls, capture.syscalls);
    assert_eq!(decoded.capture.syscall_blobs, capture.syscall_blobs);
    assert_eq!(decoded.capture.syscall_notes, capture.syscall_notes);
    assert_eq!(decoded.capture.syscall_stats, capture.syscall_stats);
    assert_eq!(decoded.capture.syscall_errnos, capture.syscall_errnos);

    let flame_only = decode_flame_tables(&raw_sections).expect("flame decode");
    assert_eq!(flame_only.capture.samples.len(), capture.samples.len());
    for (got, want) in flame_only.capture.samples.iter().zip(&capture.samples) {
        assert_eq!(got.time, want.time);
        assert_eq!(got.weight, want.weight);
        assert_eq!(got.stack, want.stack);
        assert_eq!(got.task, NONE);
    }
    assert!(flame_only.capture.syscalls.is_empty());
    assert!(flame_only.capture.syscall_blobs.is_empty());
}

#[test]
fn time_rounding_and_org_mismatch_and_keyed_checksum_checks() {
    let mut capture = build_rich_capture();
    round_capture_times(&mut capture, TimeUnit::Ms);
    for sample in &capture.samples {
        assert_eq!(sample.time % 1_000_000, 0);
    }

    let data = ChunkData {
        capture,
        chunks: vec![ChunkRow {
            agent: 1,
            number: 1,
            start: 1_000_000_000,
            end: 1_005_000_000,
            sampled_ns: 5_000_000_000,
            preset: 0,
            time_unit: TimeUnit::Ms,
            policy: 0,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };

    let sections = encode_tables(&data, TimeUnit::Ms, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
    let mut writer = ObjectWriter::new(ObjectKind::WriteAhead, ObjectLevel::None, 1, 1);
    let key_seed = writer.key_seed();
    writer
        .add_part(&PartSpec {
            org_id: 10,
            project_id: 77,
            starts_at: 1_000_000_000,
            ends_at: 1_005_000_000,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections,
        })
        .expect("add part");
    let (mut bytes, metas) = writer.finish().expect("finish");

    let first_sec = &metas[0].sections[0];
    let start = usize::try_from(first_sec.offset).expect("off");
    let end = start + first_sec.stored_len as usize;
    let slice = &bytes[start..end];
    let verified = verify_section_slice(slice, first_sec.offset, first_sec, key_seed, 10, 77, 0)
        .expect("valid 1-RTT slice");
    assert_eq!(
        verified.bytes.len() + SECTION_CHECKSUM_LEN,
        first_sec.stored_len as usize
    );

    assert!(matches!(
        verify_section_slice(slice, first_sec.offset, first_sec, key_seed, 11, 77, 0),
        Err(ObjectError::Checksum { what: "section" })
    ));
    assert!(matches!(
        verify_section_slice(slice, first_sec.offset, first_sec, key_seed, 10, 78, 0),
        Err(ObjectError::Checksum { what: "section" })
    ));
    assert!(matches!(
        verify_section_slice(slice, first_sec.offset, first_sec, key_seed, 10, 77, 1),
        Err(ObjectError::Checksum { what: "section" })
    ));
    assert!(matches!(
        verify_section_slice(slice, first_sec.offset, first_sec, key_seed ^ 1, 10, 77, 0),
        Err(ObjectError::Checksum { what: "section" })
    ));

    let reader = ObjectReader::open(&bytes).expect("open");
    assert!(matches!(
        reader.part_sections(0, Some(99)),
        Err(ObjectError::OrgMismatch {
            expected: 99,
            found: 10
        })
    ));

    let raw = reader.part_sections(0, Some(10)).expect("valid org");
    let decoded = decode_tables(&raw).expect("decode ms");
    for sample in &decoded.capture.samples {
        assert_eq!(sample.time % 1_000_000, 0);
    }

    bytes[OBJECT_HEADER_LEN] ^= 0xff;
    let reader = ObjectReader::open(&bytes).expect("part list still intact");
    assert!(matches!(
        reader.part_sections(0, Some(10)),
        Err(ObjectError::Checksum { what: "section" })
    ));
}

#[test]
fn merge_chunks_shares_strings_and_stacks_and_preserves_chunk_numbers() {
    let c1 = ChunkData {
        capture: build_rich_capture(),
        chunks: vec![ChunkRow {
            agent: 1,
            number: 10,
            start: 1_000_000_000,
            end: 1_005_000_000,
            sampled_ns: 5_000_000_000,
            preset: 0,
            time_unit: TimeUnit::Ms,
            policy: 0,
            rules: String::new(),
        }],
        dimensions: vec![DimensionRow {
            process: 0,
            name: "service.name".into(),
            value: "svc".into(),
        }],
        sanitizer_counts: Vec::new(),
    };
    let c2 = ChunkData {
        capture: build_rich_capture(),
        chunks: vec![ChunkRow {
            agent: 1,
            number: 11,
            start: 1_005_000_000,
            end: 1_010_000_000,
            sampled_ns: 5_000_000_000,
            preset: 0,
            time_unit: TimeUnit::Ms,
            policy: 0,
            rules: String::new(),
        }],
        dimensions: vec![DimensionRow {
            process: 0,
            name: "service.name".into(),
            value: "svc".into(),
        }],
        sanitizer_counts: Vec::new(),
    };

    let merged = merge_chunks(&[c1, c2]).expect("merge");
    assert_eq!(merged.chunks.len(), 2);
    assert_eq!(merged.chunks[0].number, 10);
    assert_eq!(merged.chunks[1].number, 11);
    assert_eq!(merged.capture.samples.len(), 6);
    assert_eq!(merged.capture.stacks.len(), 2);
    assert_eq!(merged.dimensions.len(), 1);
}

#[test]
fn paged_off_cpu_and_syscalls_round_trip_beyond_single_page() {
    let mut f = CaptureFixture::empty();
    let module = f.module("/bin/app", Some("abcd"), [1; 16], 4096);
    let _proc_id = f.process(1, None, 1_000);
    let t1 = f.thread(1, 1, None, 1_000);
    let f1 = f.builder_mut().frame(FrameKind::Native, module, 0x100, 0);
    let stack = f.stack(&[f1]);

    let n_off = DEFAULT_PAGE_ROWS + 5_000;
    for i in 0..n_off {
        let time = 10_000 + i64::try_from(i).expect("i") * 1_003;
        f.builder_mut()
            .off_cpu(t1, time, 500 + (i as u64 % 97), i % 2 == 0, 0);
    }

    for i in 0..1_200_usize {
        let entered = 10_000 + i64::try_from(i).expect("i") * 2_000;
        f.builder_mut().syscall(
            Syscall {
                entered,
                exited: entered + 350,
                ret: 0,
                args: [i as u64, 1, 2, 3, 4, 5],
                thread: t1,
                number: 9, // mmap has 6 args on x86_64
                stack,
                captures: NONE,
                captures_len: 0,
                abi: 0,
                outcome: CallOutcome::Returned as u8,
                flags: 0,
            },
            &[],
        );
    }

    let capture = f.finish();
    let data = ChunkData {
        capture: capture.clone(),
        chunks: Vec::new(),
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };

    let sections = encode_tables(&data, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
    let off_sec = sections
        .iter()
        .find(|s| s.kind == SectionKind::OffCpu)
        .expect("off_cpu section");
    let budget = DecodeBudget::new(super::MAX_DECOMPRESSED_OBJECT_BYTES);
    let off_reader = SectionReader::open_budgeted(&off_sec.bytes, SectionKind::OffCpu, &budget)
        .expect("open off_cpu");
    assert_eq!(off_reader.page_count(), 2);
    assert_eq!(off_reader.pages_overlapping(0, 15_000).len(), 1);

    let sys_sec = sections
        .iter()
        .find(|s| s.kind == SectionKind::Syscalls)
        .expect("syscalls section");
    let sys_reader = SectionReader::open_budgeted(&sys_sec.bytes, SectionKind::Syscalls, &budget)
        .expect("open syscalls");
    let core_only = sys_reader.read_page_frames(0, 1).expect("read core frame");
    assert!(core_only.column(0, 0).is_ok());
    assert!(core_only.column(1, 0).is_err());
    drop(core_only);

    let mut writer = ObjectWriter::new(ObjectKind::Capture, ObjectLevel::None, 1, 1);
    writer
        .add_part(&PartSpec {
            org_id: 0,
            project_id: 0,
            starts_at: 10_000,
            ends_at: 200_000_000,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections,
        })
        .expect("add part");
    let (bytes, _) = writer.finish().expect("finish");

    let reader = ObjectReader::open(&bytes).expect("open");
    let decoded = decode_tables(&reader.part_sections(0, None).expect("parts")).expect("decode");
    assert_eq!(decoded.capture.off_cpu.len(), capture.off_cpu.len());
    assert_eq!(decoded.capture.off_cpu, capture.off_cpu);
    assert_eq!(decoded.capture.syscalls, capture.syscalls);
}

#[test]
fn recoverable_reader_handles_checkpoints_and_rejects_corrupt_trailer() {
    let make_sec = |s: &[u8]| {
        let mut sw = SectionWriter::new(
            SectionKind::Strings,
            1,
            TimeUnit::Ns,
            1,
            0,
            DEFAULT_ZSTD_LEVEL,
        );
        sw.add_column(WHOLE_SECTION_GROUP, 0, Coding::Bytes, 0, s)
            .expect("col");
        sw.finish(0).expect("finish")
    };

    let mut writer = ObjectWriter::new(ObjectKind::Capture, ObjectLevel::None, 100, 1);
    writer
        .add_part(&PartSpec {
            org_id: 0,
            project_id: 0,
            starts_at: 100,
            ends_at: 200,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections: vec![make_sec(b"first\0")],
        })
        .expect("p1");
    writer.write_checkpoint().expect("write cp1");
    let mut full = writer.take_bytes().expect("take cp1");
    let len_after_cp1 = full.len();

    writer
        .add_part(&PartSpec {
            org_id: 0,
            project_id: 0,
            starts_at: 200,
            ends_at: 300,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections: vec![make_sec(b"second\0")],
        })
        .expect("p2");
    writer.write_checkpoint().expect("write cp2");
    writer.write_final_footer().expect("write final");
    full.extend_from_slice(&writer.take_bytes().expect("take cp2"));

    let r_full = ObjectReader::open_recoverable(&full).expect("open full");
    assert!(!r_full.truncated);
    assert_eq!(r_full.parts().len(), 2);

    let cut = len_after_cp1 + 5;
    let r_trunc = ObjectReader::open_recoverable(&full[..cut]).expect("recover cp1");
    assert!(r_trunc.truncated);
    assert_eq!(r_trunc.parts().len(), 1);

    let mut bad = full;
    let checksum_byte = bad.len() - 10;
    bad[checksum_byte] ^= 0x01;
    assert!(ObjectReader::open_recoverable(&bad).is_err());
}

#[test]
fn binned_2b_extremes_and_malformed_inputs() {
    let values = vec![
        0,
        1,
        2,
        3,
        4,
        7,
        8,
        15,
        16,
        1_000,
        1_000_000_000,
        (1_u64 << 62) - 1,
        1_u64 << 62,
        (1_u64 << 63) - 1,
        1_u64 << 63,
        u64::MAX - 1,
        u64::MAX,
    ];
    let (classes, mantissa) = encode_binned_2b(&values);
    let decoded = decode_binned_2b(&classes, &mantissa, values.len()).expect("decode extremes");
    assert_eq!(decoded, values);

    assert!(decode_binned_2b(&[252], &[], 1).is_err());
    assert!(decode_binned_2b(&[255], &[0; 16], 1).is_err());
}

proptest! {
    #[test]
    fn zigzag_round_trips(value in any::<i64>()) {
        prop_assert_eq!(zigzag_decode(zigzag_encode(value)), value);
    }

    #[test]
    fn varints_round_trip(values in prop::collection::vec(any::<u64>(), 0..200)) {
        let encoded = encode_varints(&values);
        let decoded = decode_varints(&encoded, values.len()).expect("decode");
        prop_assert_eq!(decoded, values);
    }

    #[test]
    fn binned_2b_round_trip(values in prop::collection::vec(any::<u64>(), 0..300)) {
        let (classes, mantissa) = encode_binned_2b(&values);
        let decoded = decode_binned_2b(&classes, &mantissa, values.len()).expect("decode");
        prop_assert_eq!(decoded, values);
    }

    #[test]
    fn bp_tree_forest_round_trip(
        parents in prop::collection::vec(0_u32..32, 0..120),
    ) {
        let valid_parents: Vec<u32> = parents
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                if i == 0 || p % 5 == 0 {
                    NONE
                } else {
                    p % u32::try_from(i).expect("i")
                }
            })
            .collect();
        let (dfs_parents, old_to_dfs, dfs_to_old) = forest_to_dfs(&valid_parents);
        prop_assert_eq!(dfs_parents.len(), valid_parents.len());
        prop_assert_eq!(dfs_to_old.len(), valid_parents.len());

        let bp = encode_bp_tree(&dfs_parents);
        let decoded = decode_bp_tree(&bp, valid_parents.len()).expect("decode bp");
        prop_assert_eq!(&decoded, &dfs_parents);

        for (old, &old_p) in valid_parents.iter().enumerate() {
            let new_i = old_to_dfs[old] as usize;
            let expected_p = if old_p == NONE {
                NONE
            } else {
                old_to_dfs[old_p as usize]
            };
            prop_assert_eq!(decoded[new_i], expected_p);
        }
    }

    #[test]
    fn sparse_histogram40_round_trip(
        rows in prop::collection::vec(
            prop::collection::vec((0_usize..40, 0_u64..10_000), 0..8),
            0..40,
        )
    ) {
        let hists: Vec<[u64; 40]> = rows
            .iter()
            .map(|entries| {
                let mut h = [0_u64; 40];
                for &(bucket, val) in entries {
                    h[bucket] = val;
                }
                h
            })
            .collect();
        let encoded = encode_sparse_histograms(&hists);
        let decoded = decode_sparse_histograms(&encoded, hists.len(), None).expect("decode hist");
        prop_assert_eq!(decoded, hists);
    }

    #[test]
    fn non_zero_bitmap_round_trip(
        values in prop::collection::vec(
            prop_oneof![Just(0_u64), any::<u64>()],
            0..250,
        )
    ) {
        let encoded = encode_nonzero_u64(&values);
        let decoded = decode_nonzero_u64(&encoded, values.len()).expect("decode nz");
        prop_assert_eq!(decoded, values);
    }

    #[test]
    fn section_index_round_trip(
        part_index in any::<u32>(),
        entries in prop::collection::vec(
            (any::<u16>(), any::<u64>(), 0_u64..1_000_000_000, any::<u32>(), any::<u32>(), any::<u64>()),
            0..32,
        )
    ) {
        let metas: Vec<SectionMeta> = entries
            .into_iter()
            .map(|(kind, key, offset, stored_len, rows, checksum)| SectionMeta {
                kind,
                key,
                offset,
                stored_len,
                rows,
                checksum,
            })
            .collect();
        let encoded = encode_section_index(part_index, &metas);
        let (got_part, got_metas) = decode_section_index(&encoded).expect("decode index");
        prop_assert_eq!(got_part, part_index);
        prop_assert_eq!(got_metas, metas);
    }

    #[test]
    fn delta_and_relative_round_trip(
        uvals in prop::collection::vec(any::<u64>(), 0..100),
        ivals in prop::collection::vec(any::<i64>(), 0..100),
        base in any::<i64>(),
    ) {
        prop_assert_eq!(&delta_decode_u64(&delta_encode_u64(&uvals)), &uvals);
        prop_assert_eq!(&delta_decode_i64(&delta_encode_i64(&ivals, base), base), &ivals);
        let keys: Vec<u32> = (0..uvals.len())
            .map(|i| u32::try_from(i % 5).expect("mod 5"))
            .collect();
        let dbk = delta_by_key_encode_u64(&uvals, &keys);
        prop_assert_eq!(&delta_by_key_decode_u64(&dbk, &keys).expect("dbk"), &uvals);
        let anchor: Vec<i64> = ivals.iter().map(|v| v.wrapping_sub(17)).collect();
        let rel = relative_encode_i64(&ivals, &anchor);
        prop_assert_eq!(&relative_decode_i64(&rel, &anchor).expect("rel"), &ivals);
    }

    #[test]
    fn dict_and_words_round_trip(
        values in prop::collection::vec(0_u64..16, 0..150),
        count in 0_usize..20,
        words in 1_usize..4,
    ) {
        let encoded = encode_dict_u64(&values);
        prop_assert_eq!(decode_dict_u64(&encoded, values.len()).expect("dict"), values);

        let stride = words * 8;
        let records: Vec<Vec<u8>> = (0..count)
            .map(|r| {
                (0..stride)
                    .map(|b| u8::try_from((r * 31 + b) & 0xff).expect("byte"))
                    .collect()
            })
            .collect();
        let refs: Vec<&[u8]> = records.iter().map(Vec::as_slice).collect();
        let encoded = encode_words(&refs, stride);
        let decoded = decode_words(&encoded, count, stride).expect("words");
        let flat: Vec<u8> = records.into_iter().flatten().collect();
        prop_assert_eq!(decoded, flat);
    }
}

#[test]
fn event_bundle_round_trips_with_shared_tier_a_symbols() {
    let capture = build_rich_capture();
    let data = ChunkData {
        capture: capture.clone(),
        chunks: vec![ChunkRow {
            agent: 9,
            number: 1,
            start: 1_000_000_000,
            end: 1_005_000_000,
            sampled_ns: 4_800_000_000,
            preset: 0,
            time_unit: TimeUnit::Ns,
            policy: 1,
            rules: "demo".into(),
        }],
        dimensions: vec![DimensionRow {
            process: 0,
            name: "service.name".into(),
            value: "demo-svc".into(),
        }],
        sanitizer_counts: Vec::new(),
    };
    let mut shared_strings = capture.strings.clone();
    for extra in ["demo", "service.name", "demo-svc"] {
        shared_strings.extend_from_slice(extra.as_bytes());
        shared_strings.push(0);
    }

    let shared_proc_ids: Vec<u32> = (0..capture.processes.len())
        .map(|i| u32::try_from(i).expect("u32"))
        .collect();
    let bundle_secs = super::encode_event_bundle(
        &data,
        &shared_strings,
        &shared_proc_ids,
        TimeUnit::Ns,
        DEFAULT_ZSTD_LEVEL,
        9,
    )
    .expect("encode bundle");
    for sec in &bundle_secs {
        assert!(!matches!(
            sec.kind,
            SectionKind::Strings
                | SectionKind::Modules
                | SectionKind::Frames
                | SectionKind::FrameSymbols
                | SectionKind::Lines
                | SectionKind::Functions
                | SectionKind::Stacks
                | SectionKind::Sites
        ));
    }

    let mut w = ObjectWriter::new(ObjectKind::WriteAhead, ObjectLevel::None, 1, 1);
    w.add_part(&PartSpec {
        org_id: 1,
        project_id: 1,
        starts_at: 1_000_000_000,
        ends_at: 1_005_000_000,
        signal: Signal::Profile,
        part: PartKind::Chunks,
        sections: bundle_secs,
    })
    .expect("add part");
    let (bytes, _) = w.finish().expect("finish");
    let reader = ObjectReader::open(&bytes).expect("open");
    let raw = reader.part_sections(0, Some(1)).expect("sections");

    let shared = super::SharedSymbols {
        strings: &shared_strings,
        ..capture.symbols()
    };
    let decoded = super::decode_event_bundle(&raw, &shared, false).expect("decode full bundle");
    assert_eq!(decoded.chunks, data.chunks);
    assert_eq!(decoded.dimensions, data.dimensions);
    assert_eq!(decoded.capture.samples, capture.samples);
    assert_eq!(decoded.capture.off_cpu, capture.off_cpu);
    assert_eq!(decoded.capture.syscalls, capture.syscalls);
    assert_eq!(decoded.capture.syscall_stats, capture.syscall_stats);

    let flame = super::decode_event_bundle(&raw, &shared, true).expect("decode flame bundle");
    assert_eq!(flame.capture.samples.len(), capture.samples.len());
    assert!(flame.capture.syscalls.is_empty());

    let tight_budget = DecodeBudget::new(64 * 1024);
    let light_flame =
        super::decode_flame_bundle(&raw, &shared, &tight_budget).expect("decode light flame");
    assert_eq!(light_flame.samples.len(), capture.samples.len());
    for (got, expected) in light_flame.samples.iter().zip(&capture.samples) {
        assert_eq!(got.time, expected.time);
        assert_eq!(got.weight, expected.weight);
        assert_eq!(got.stack, expected.stack);
    }
}

#[test]
fn section_kind_flame_filter_covers_core_tables() {
    assert!(SectionKind::Samples.needed_for_flame());
    assert!(SectionKind::Functions.needed_for_flame());
    assert!(!SectionKind::Syscalls.needed_for_flame());
    assert!(!SectionKind::SyscallBlobs.needed_for_flame());
}

#[test]
fn object_reader_rejects_overlapping_parts_and_multipart_posts() {
    let make_strings = || {
        let mut sw = SectionWriter::new(
            SectionKind::Strings,
            1,
            TimeUnit::Ns,
            1,
            0,
            DEFAULT_ZSTD_LEVEL,
        );
        sw.add_column(WHOLE_SECTION_GROUP, 0, Coding::Bytes, 0, b"ok\0")
            .expect("add_column");
        sw.finish(0).expect("finish section")
    };
    let mut writer = ObjectWriter::new(ObjectKind::WriteAhead, ObjectLevel::None, 100, 1);
    let _ = writer.key_seed();
    for _ in 0..2 {
        writer
            .add_part(&PartSpec {
                org_id: 1,
                project_id: 1,
                starts_at: 100,
                ends_at: 200,
                signal: Signal::Profile,
                part: PartKind::Chunks,
                sections: vec![make_strings()],
            })
            .expect("add part");
    }
    let (bytes, _) = writer.finish().expect("finish wal");
    assert!(ObjectReader::open(&bytes).is_ok());

    let len = bytes.len();
    let trailer_start = len - TRAILER_LEN;
    let list_off = usize::try_from(u64::from_le_bytes(
        bytes[trailer_start..trailer_start + 8]
            .try_into()
            .expect("u64"),
    ))
    .expect("usize");
    let list_len = usize::try_from(u64::from_le_bytes(
        bytes[trailer_start + 8..trailer_start + 16]
            .try_into()
            .expect("u64"),
    ))
    .expect("usize");
    let list_uncompressed = usize::try_from(u64::from_le_bytes(
        bytes[trailer_start + 16..trailer_start + 24]
            .try_into()
            .expect("u64"),
    ))
    .expect("usize");
    let mut raw_list =
        zstd::bulk::decompress(&bytes[list_off..list_off + list_len], list_uncompressed)
            .expect("decompress list");
    raw_list[120 + 32..120 + 40].copy_from_slice(&(OBJECT_HEADER_LEN as u64).to_le_bytes());
    let recompressed = zstd::bulk::compress(&raw_list, DEFAULT_ZSTD_LEVEL).expect("recompress");
    let mut overlapping = bytes[..list_off].to_vec();
    overlapping.extend_from_slice(&recompressed);
    let header = super::parse_object_header(&bytes).expect("header");
    let new_sum = part_list_checksum(&header, &recompressed);
    overlapping.extend_from_slice(&(list_off as u64).to_le_bytes());
    overlapping.extend_from_slice(&(recompressed.len() as u64).to_le_bytes());
    overlapping.extend_from_slice(&(raw_list.len() as u64).to_le_bytes());
    overlapping.extend_from_slice(&new_sum.to_le_bytes());
    overlapping.extend_from_slice(b"USCOPEOE");
    assert!(matches!(
        ObjectReader::open(&overlapping),
        Err(ObjectError::Layout(_))
    ));
}

#[test]
fn decode_tables_enforces_cumulative_decompression_budget() {
    let mut strings = vec![b'a'; 128 * 1024];
    strings.push(0);
    let rows = 4_000_u32;
    let varint_zeros = vec![0_u8; rows as usize];
    let mut sw = SectionWriter::new(
        SectionKind::Strings,
        super::TABLE_VERSION,
        TimeUnit::Ns,
        1,
        0,
        DEFAULT_ZSTD_LEVEL,
    );
    sw.add_column(WHOLE_SECTION_GROUP, 0, Coding::Bytes, 0, &strings)
        .expect("strings col");
    let mut sections = vec![sw.finish(0).expect("strings section")];
    for (kind, u32_cols, u8_cols) in [
        (SectionKind::Lines, 4_u8, 0_u8),
        (SectionKind::Functions, 4, 1),
        (SectionKind::Sites, 4, 1),
    ] {
        let mut sw = SectionWriter::new(
            kind,
            super::TABLE_VERSION,
            TimeUnit::Ns,
            rows,
            0,
            DEFAULT_ZSTD_LEVEL,
        );
        for id in 0..u32_cols {
            sw.add_column(
                WHOLE_SECTION_GROUP,
                id,
                Coding::VarintPlain,
                0,
                &varint_zeros,
            )
            .expect("u32 col");
        }
        for offset in 0..u8_cols {
            sw.add_column(
                WHOLE_SECTION_GROUP,
                u32_cols + offset,
                Coding::Bytes,
                0,
                &varint_zeros,
            )
            .expect("u8 col");
        }
        sections.push(sw.finish(0).expect("section"));
    }
    let mut writer = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, 100, 1);
    writer
        .add_part(&PartSpec {
            org_id: 1,
            project_id: 1,
            starts_at: 100,
            ends_at: 200,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections,
        })
        .expect("add part");
    let (bytes, _) = writer.finish().expect("finish post");
    let reader = ObjectReader::open(&bytes).expect("open");
    let raw_sections = reader.part_sections(0, None).expect("sections");
    assert!(matches!(
        super::decode_tables_budgeted(&raw_sections, 160 * 1024),
        Err(ObjectError::OverBudget)
    ));
}

#[test]
fn shift_capture_times_shifts_all_timestamps_and_preserves_unseen() {
    let mut capture = build_rich_capture();
    let delta = 1_700_000_000_000_000_000_i64;
    let (before_start, before_end) = capture.span();
    let before_sample = capture.samples.time[0];
    let before_proc = capture.processes.start[0];
    capture.syscalls.entered[0] = crate::capture::records::UNSEEN;
    let before_exit = capture.syscalls.exited[0];

    shift_capture_times(&mut capture, delta);

    assert_eq!(capture.span(), (before_start + delta, before_end + delta));
    assert_eq!(capture.samples.time[0], before_sample + delta);
    assert_eq!(capture.processes.start[0], before_proc + delta);
    assert_eq!(capture.syscalls.entered[0], crate::capture::records::UNSEEN);
    assert_eq!(capture.syscalls.exited[0], before_exit + delta);
}

#[test]
fn decode_tables_enforces_budget_on_repeated_string_references() {
    let mut strings = vec![b'x'; 2 * 1024 * 1024];
    strings.push(0);
    let mut sw = SectionWriter::new(
        SectionKind::Strings,
        super::TABLE_VERSION,
        TimeUnit::Ns,
        1,
        0,
        DEFAULT_ZSTD_LEVEL,
    );
    sw.add_column(WHOLE_SECTION_GROUP, 0, Coding::Bytes, 0, &strings)
        .expect("strings col");
    let strings_sec = sw.finish(0).expect("strings section");

    let rows = 80_u32;
    let zeros = vec![0_u8; rows as usize];
    let ones = vec![1_u8; rows as usize];
    let mut dw = SectionWriter::new(
        SectionKind::Dimensions,
        super::TABLE_VERSION,
        TimeUnit::Ns,
        rows,
        0,
        DEFAULT_ZSTD_LEVEL,
    );
    dw.add_column(WHOLE_SECTION_GROUP, 0, Coding::VarintPlain, 0, &zeros)
        .expect("proc col");
    dw.add_column(WHOLE_SECTION_GROUP, 1, Coding::VarintPlain, 0, &ones)
        .expect("name col");
    dw.add_column(WHOLE_SECTION_GROUP, 2, Coding::VarintPlain, 0, &ones)
        .expect("val col");
    let dims_sec = dw.finish(0).expect("dims section");

    let mut writer = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, 100, 1);
    writer
        .add_part(&PartSpec {
            org_id: 1,
            project_id: 1,
            starts_at: 100,
            ends_at: 200,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections: vec![strings_sec, dims_sec],
        })
        .expect("add part");
    let (bytes, _) = writer.finish().expect("finish");
    let reader = ObjectReader::open(&bytes).expect("open");
    let raw_sections = reader.part_sections(0, None).expect("sections");
    assert!(matches!(
        decode_tables(&raw_sections),
        Err(ObjectError::OverBudget)
    ));
}

#[test]
fn large_syscall_blobs_over_32_mib_page_and_round_trip_in_usprof() {
    let mut f = CaptureFixture::empty();
    f.process(1, Some("big-blobs"), 1_000);
    let thread_id = f.thread(1, 1, Some("main"), 1_000);
    let mut cap = f.finish();

    let chunk_payload = vec![b'A'; 100 * 1024];
    let call_count = 330_usize;
    cap.syscall_blobs
        .reserve(call_count * (chunk_payload.len() + 12));
    for i in 0..call_count {
        let start = u32::try_from(cap.syscall_blobs.len()).expect("u32");
        cap.syscall_blobs.extend_from_slice(&[1_u8, 0, 0, 0]);
        cap.syscall_blobs.extend_from_slice(&0_u32.to_le_bytes());
        cap.syscall_blobs.extend_from_slice(
            &u32::try_from(chunk_payload.len())
                .expect("u32")
                .to_le_bytes(),
        );
        cap.syscall_blobs.extend_from_slice(&chunk_payload);
        let len = u32::try_from(cap.syscall_blobs.len()).expect("u32") - start;
        let idx_i64 = i64::try_from(i).expect("i64");
        let ret_i64 = i64::try_from(chunk_payload.len()).expect("i64");
        cap.syscalls.push(Syscall {
            entered: 1_000 + idx_i64 * 10,
            exited: 1_005 + idx_i64 * 10,
            ret: ret_i64,
            args: [1, 0, chunk_payload.len() as u64, 0, 0, 0],
            thread: thread_id,
            number: 1,
            stack: NONE,
            captures: start,
            captures_len: len,
            abi: 0,
            outcome: 0,
            flags: 0,
        });
    }

    let mut encoded_bytes = Vec::new();
    crate::capture::file::write(&cap, &mut encoded_bytes)
        .expect("write >32 MiB syscall_blobs capture");
    let reopened =
        crate::capture::file::read(&encoded_bytes).expect("reopen >32 MiB syscall_blobs capture");
    assert_eq!(reopened.capture.syscalls.len(), cap.syscalls.len());
    assert_eq!(
        reopened.capture.syscall_blobs.len(),
        cap.syscall_blobs.len()
    );
    assert_eq!(reopened.capture.syscall_blobs, cap.syscall_blobs);
}

#[test]
fn quantized_page_bounds_match_decoded_timestamps() {
    let mut f = CaptureFixture::empty();
    f.process(1, Some("q"), 1_000);
    let thread_id = f.thread(1, 1, Some("main"), 1_000);
    let frame = f.builder_mut().frame(FrameKind::Native, NONE, 0x1000, 0);
    let stack = f.stack(&[frame]);
    let total = super::DEFAULT_PAGE_ROWS + 8;
    for i in 0..total {
        let ts = 1_999_i64 + i64::try_from(i).expect("i64") * 1_000;
        f.sample(thread_id, ts, 100, stack);
        f.builder_mut().off_cpu(thread_id, ts, 100, false, 0);
    }
    let cap = f.finish();
    let data = ChunkData {
        capture: cap,
        chunks: Vec::new(),
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };
    let sections = encode_tables(&data, TimeUnit::Us, DEFAULT_ZSTD_LEVEL, 0).expect("encode");

    let samples_sec = sections
        .iter()
        .find(|sec| sec.kind == SectionKind::Samples)
        .expect("samples");
    let reader = SectionReader::open(&samples_sec.bytes, SectionKind::Samples).expect("open");
    assert_eq!(reader.page_count(), 2);
    assert_eq!(reader.pages_overlapping(1_000, 1_000), vec![0]);

    let offcpu_sec = sections
        .iter()
        .find(|sec| sec.kind == SectionKind::OffCpu)
        .expect("offcpu");
    let off_reader = SectionReader::open(&offcpu_sec.bytes, SectionKind::OffCpu).expect("open");
    assert_eq!(off_reader.page_count(), 2);
    assert_eq!(off_reader.pages_overlapping(1_000, 1_000), vec![0]);
}

#[test]
fn event_bundle_preserves_machine_local_process_subset() {
    use super::RawSection;

    let build_subset = |procs: &[(u32, &str)]| {
        let mut f = CaptureFixture::empty();
        for &(pid, name) in procs {
            f.process(pid, Some(name), 1_000);
        }
        let t0 = f.thread(100, 100, Some("main"), 1_000);
        let frame = f.builder_mut().frame(FrameKind::Native, NONE, 0x1000, 0);
        let stack = f.stack(&[frame]);
        f.sample(t0, 2_000, 500, stack);
        f.finish()
    };
    let shared_cap = build_subset(&[
        (100, "alpha"),
        (200, "beta-idle"),
        (300, "gamma-other-machine"),
    ]);
    let local_cap = build_subset(&[(100, "alpha"), (200, "beta-idle")]);

    let data = ChunkData {
        capture: local_cap,
        chunks: Vec::new(),
        dimensions: vec![DimensionRow {
            process: 1,
            name: "service.name".into(),
            value: "idle-svc".into(),
        }],
        sanitizer_counts: Vec::new(),
    };
    let mut shared_strings = shared_cap.strings.clone();
    for extra in ["service.name", "idle-svc"] {
        shared_strings.extend_from_slice(extra.as_bytes());
        shared_strings.push(0);
    }

    let bundle_secs = super::encode_event_bundle(
        &data,
        &shared_strings,
        &[0, 1],
        TimeUnit::Ns,
        DEFAULT_ZSTD_LEVEL,
        7,
    )
    .expect("encode");
    let raw: Vec<RawSection<'_>> = bundle_secs
        .iter()
        .map(|s| RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let shared = super::SharedSymbols {
        strings: &shared_strings,
        ..shared_cap.symbols()
    };

    let decoded = super::decode_event_bundle(&raw, &shared, false).expect("decode");
    assert_eq!(decoded.capture.processes.len(), 2);
    assert_eq!(decoded.capture.processes.pid[0], 100);
    assert_eq!(decoded.capture.processes.pid[1], 200);
    assert_eq!(decoded.capture.threads.process[0], 0);
    assert_eq!(decoded.dimensions[0].process, 1);
}

#[test]
fn event_bundle_without_process_membership_section_remains_compatible() {
    use super::{RawSection, decode_event_bundle, encode_event_bundle};

    let mut f = CaptureFixture::empty();
    f.process(100, Some("alpha"), 1_000);
    let p1 = f.process(200, Some("beta"), 1_000);
    let t1 = f.thread(200, 201, None, 1_000);
    let frame = f.builder_mut().frame(FrameKind::Native, NONE, 0x1000, 0);
    let s = f.stack(&[frame]);
    f.sample(t1, 1_500, 10, s);
    let cap = f.finish();

    let shared = cap.symbols();
    let data = ChunkData {
        capture: cap.clone(),
        chunks: vec![ChunkRow {
            agent: 1,
            number: 1,
            start: 1_000,
            end: 2_000,
            sampled_ns: 1_000,
            preset: 0,
            time_unit: TimeUnit::Ns,
            policy: 0,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };

    let encoded = encode_event_bundle(
        &data,
        &cap.strings,
        &[p1],
        TimeUnit::Ns,
        DEFAULT_ZSTD_LEVEL,
        7,
    )
    .expect("encode bundle");
    let raw_without_processes: Vec<RawSection<'_>> = encoded
        .iter()
        .filter(|sec| sec.kind != SectionKind::Processes)
        .map(|sec| RawSection {
            kind: sec.kind,
            rows: sec.rows,
            key: sec.key,
            checksum: 0,
            bytes: &sec.bytes,
        })
        .collect();

    let decoded =
        decode_event_bundle(&raw_without_processes, &shared, false).expect("legacy bundle decode");
    assert_eq!(decoded.capture.processes.len(), 2);
    assert_eq!(decoded.capture.threads.len(), 1);
    assert_eq!(decoded.capture.threads.process[0], p1);

    let empty_data = ChunkData {
        capture: CaptureFixture::empty().finish(),
        chunks: vec![ChunkRow {
            agent: 2,
            number: 1,
            start: 1_000,
            end: 2_000,
            sampled_ns: 0,
            preset: 0,
            time_unit: TimeUnit::Ns,
            policy: 0,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };
    let encoded_empty = encode_event_bundle(
        &empty_data,
        &cap.strings,
        &[],
        TimeUnit::Ns,
        DEFAULT_ZSTD_LEVEL,
        8,
    )
    .expect("encode empty bundle");
    assert!(
        encoded_empty
            .iter()
            .any(|sec| sec.kind == SectionKind::Processes && sec.rows == 0)
    );
    let raw_empty: Vec<RawSection<'_>> = encoded_empty
        .iter()
        .map(|sec| RawSection {
            kind: sec.kind,
            rows: sec.rows,
            key: sec.key,
            checksum: 0,
            bytes: &sec.bytes,
        })
        .collect();
    let decoded_empty =
        decode_event_bundle(&raw_empty, &shared, false).expect("decode empty bundle");
    assert!(decoded_empty.capture.processes.is_empty());
}

proptest! {
    #[test]
    fn prop_section_writer_multi_page_and_narrow_decoders_agree(
        pages in proptest::collection::vec(
            proptest::collection::vec(any::<u8>(), 1..32),
            1..5
        )
    ) {
        let total_rows: usize = pages.iter().map(Vec::len).sum();
        let mut sw = SectionWriter::new(
            SectionKind::Samples,
            super::TABLE_VERSION,
            TimeUnit::Ns,
            u32::try_from(total_rows).expect("rows"),
            0,
            DEFAULT_ZSTD_LEVEL,
        );
        let mut key_base = 100_i64;
        for vals in &pages {
            let u64s: Vec<u64> = vals.iter().map(|&b| u64::from(b)).collect();
            sw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &u64s, false).expect("add col");
            sw.finish_page(
                key_base,
                key_base + i64::try_from(vals.len()).expect("len"),
                u32::try_from(vals.len()).expect("len"),
            )
            .expect("finish page");
            key_base += 1000;
        }
        let encoded = sw.finish_paged(0).expect("finish paged");
        let budget = DecodeBudget::new(1 << 20);
        let reader = SectionReader::open_budgeted(&encoded.bytes, SectionKind::Samples, &budget)
            .expect("open section");
        prop_assert_eq!(reader.rows as usize, total_rows);
        prop_assert_eq!(reader.page_count(), pages.len());
        prop_assert_eq!(reader.page_entry(0).unwrap().min_key.get(), 100);
        if pages.len() == 1 {
            prop_assert!(reader.read_single_page().is_ok());
        } else {
            prop_assert!(reader.read_single_page().is_err());
        }
        for (idx, expected) in pages.iter().enumerate() {
            let page = reader.read_page(idx).expect("read page");
            let col = page.column(WHOLE_SECTION_GROUP, 0).expect("col 0");
            let as_u64 = col.decode_u64(expected.len(), Some(&budget)).expect("u64");
            let as_u32 = col.decode_u32(expected.len(), Some(&budget)).expect("u32");
            let as_u8 = col.decode_u8(expected.len(), Some(&budget)).expect("u8");
            prop_assert_eq!(as_u8, expected.clone());
            prop_assert_eq!(as_u32, expected.iter().map(|&b| u32::from(b)).collect::<Vec<_>>());
            prop_assert_eq!(as_u64, expected.iter().map(|&b| u64::from(b)).collect::<Vec<_>>());
        }
    }
}

#[test]
fn object_header_tamper_is_detected_and_project_mismatch_rejected() {
    let capture = build_rich_capture();
    let data = ChunkData {
        capture,
        chunks: vec![ChunkRow {
            agent: 7,
            number: 1,
            start: 1_000_000_000,
            end: 1_005_000_000,
            sampled_ns: 1_000,
            preset: 0,
            time_unit: TimeUnit::Us,
            policy: 1,
            rules: String::new(),
        }],
        dimensions: vec![DimensionRow {
            process: 0,
            name: "service.name".into(),
            value: "api".into(),
        }],
        sanitizer_counts: Vec::new(),
    };
    let sections = encode_tables(&data, TimeUnit::Us, DEFAULT_ZSTD_LEVEL, 1).expect("encode");
    let mut writer = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, 1_005_000_000, 7);
    writer
        .add_part(&PartSpec {
            org_id: 42,
            project_id: 99,
            starts_at: 1_000_000_000,
            ends_at: 1_005_000_000,
            signal: Signal::Profile,
            part: PartKind::Chunks,
            sections,
        })
        .expect("add part");
    let (bytes, _) = writer.finish().expect("finish");

    for offset in 0..OBJECT_HEADER_LEN {
        let mut tampered = bytes.clone();
        tampered[offset] ^= 0x01;
        assert!(
            ObjectReader::open(&tampered).is_err(),
            "header byte {offset} tamper must fail verification"
        );
    }

    let reader = ObjectReader::open(&bytes).expect("open valid");
    assert!(matches!(
        reader.part_sections_checked(0, Some(42), Some(100)),
        Err(ObjectError::ProjectMismatch {
            expected: 100,
            found: 99
        })
    ));
    assert!(reader.part_sections_checked(0, Some(42), Some(99)).is_ok());
}

#[test]
fn tables_round_trip_all_time_units_and_merge_chunks_preserves_duplicates() {
    let mut f = CaptureFixture::empty();
    let p1 = f.process(10, None, 1_000_000);
    let t1 = f.thread(10, 10, None, 1_000_000);
    let m1 = f.module("/bin/a", None, [1; 16], 4096);
    let f1 = f.builder_mut().frame(FrameKind::Native, m1, 0x100, 0);
    let s1 = f.stack(&[f1]);
    f.sample(t1, 2_000_000, 10_000, s1);
    let dup1 = f.builder_mut().string("duplicate");
    let dup2 = f.builder_mut().string("duplicate");
    assert_eq!(dup1, dup2);
    let mut cap1 = f.finish();
    cap1.strings.extend_from_slice(b"duplicate\0");

    for unit in [TimeUnit::Ns, TimeUnit::Us, TimeUnit::Ms] {
        let chunk = ChunkData {
            capture: cap1.clone(),
            chunks: vec![ChunkRow {
                agent: 1,
                number: 1,
                start: 1_000_000,
                end: 3_000_000,
                sampled_ns: 10_000,
                preset: 0,
                time_unit: unit,
                policy: 1,
                rules: "r1".into(),
            }],
            dimensions: vec![DimensionRow {
                process: p1,
                name: "service.name".into(),
                value: "svc".into(),
            }],
            sanitizer_counts: vec![SanitizerCountRow {
                rule: "r1".into(),
                field: 8,
                fired: u64::MAX - 1,
            }],
        };
        let enc = encode_tables(&chunk, unit, DEFAULT_ZSTD_LEVEL, 5).expect("encode");
        let raw: Vec<super::RawSection<'_>> = enc
            .iter()
            .map(|s| super::RawSection {
                kind: s.kind,
                rows: s.rows,
                key: s.key,
                checksum: 0,
                bytes: &s.bytes,
            })
            .collect();
        let dec = decode_tables(&raw).expect("decode");
        assert_eq!(dec.capture.samples.len(), 1);
        assert_eq!(dec.chunks[0].start, 1_000_000);

        let merged = merge_chunks(&[chunk.clone(), chunk]).expect("merge");
        assert_eq!(merged.capture.samples.len(), 2);
        assert_eq!(merged.sanitizer_counts[0].fired, u64::MAX);
    }
}

#[test]
fn syscalls_exceeding_u16_max_round_trip_with_blobs_and_darwin_errnos_format_by_abi() {
    use std::sync::Arc;

    use crate::capture::records::Syscall;
    use crate::view::{AnswerOptions, CaptureView};

    let mut f = CaptureFixture::empty();
    f.process(99, None, 1_000);
    let tid = f.thread(99, 99, None, 1_000);
    let mut cap = f.finish();

    // 1. High syscall number (> u16::MAX) with a captured blob must round-trip through USCOPEOB.
    let blob = CaptureFixture::syscall_blob(0, 0, b"test");
    let blob_len = u32::try_from(blob.len()).expect("u32");
    cap.syscall_blobs = blob;
    cap.syscalls.push(Syscall {
        entered: 1_100,
        exited: 1_200,
        ret: -38,
        args: [0x1234, 0, 0, 0, 0, 0],
        thread: tid,
        number: 0x1_0005,
        stack: NONE,
        captures: 0,
        captures_len: blob_len,
        abi: microscope_syscalls::Abi::X86_64.code(),
        outcome: 0,
        flags: 0,
    });
    // 2. DarwinBsd read failing with EAGAIN (35 on Darwin; 35 on Linux is EDEADLK!).
    cap.syscalls.push(Syscall {
        entered: 1_300,
        exited: 1_400,
        ret: -35,
        args: [3, 0x2000, 64, 0, 0, 0],
        thread: tid,
        number: 3, // Darwin BSD SYS_read
        stack: NONE,
        captures: NONE,
        captures_len: 0,
        abi: microscope_syscalls::Abi::DarwinBsd.code(),
        outcome: 1, // Outcome::Failed (ret holds -errno = -35)
        flags: 0,
    });

    let chunk = ChunkData {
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
    let enc = encode_tables(&chunk, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
    let raw: Vec<super::RawSection<'_>> = enc
        .iter()
        .map(|s| super::RawSection {
            kind: s.kind,
            rows: s.rows,
            key: s.key,
            checksum: 0,
            bytes: &s.bytes,
        })
        .collect();
    let dec = decode_tables(&raw).expect("decode");
    assert_eq!(dec.capture.syscalls.len(), 2);
    assert_eq!(dec.capture.syscalls.number[0], 0x1_0005);
    assert_eq!(dec.capture.syscalls.captures_len[0], blob_len);

    let view = CaptureView::new(Arc::new(dec.capture), "1".into(), "test".into(), None);
    let (summary, _) = view
        .answer(
            "syscallSummary",
            serde_json::json!({}),
            AnswerOptions::default(),
        )
        .expect("summary");
    let rows = summary["rows"].as_array().expect("rows array");
    let read_row = rows
        .iter()
        .find(|r| r["name"].as_str().is_some_and(|n| n.starts_with("read")))
        .expect("Darwin read row");
    assert_eq!(read_row["errnos"][0]["name"].as_str(), Some("EAGAIN"));

    let call_name = read_row["name"].as_str().expect("name");
    let (detail, _) = view
        .answer(
            "syscallDetail",
            serde_json::json!({ "call": call_name }),
            AnswerOptions::default(),
        )
        .expect("detail");
    assert_eq!(detail["errnos"][0]["name"].as_str(), Some("EAGAIN"));
}

proptest! {
    #[test]
    fn prop_uscopeob_chunk_data_round_trips_across_time_units(
        unit_idx in 0_usize..3,
        proc_specs in prop::collection::vec(
            (
                1_u32..500,
                prop::collection::vec((1_000_000_i64..50_000_000, 1_u64..100_000), 1..5),
                prop::collection::vec((1_000_000_i64..50_000_000, 1_u64..50_000, any::<bool>()), 0..3),
                prop::collection::vec((1_000_000_i64..40_000_000, 1_i64..500_000), 0..3),
                prop::collection::vec((1_000_000_i64..40_000_000, 0_u32..60, prop::collection::vec(32_u8..127, 1..24)), 0..3),
            ),
            1..4,
        ),
        sanitizer_fired in 0_u64..10_000,
    ) {
        use crate::capture::records::Zone;

        let unit = [TimeUnit::Ns, TimeUnit::Us, TimeUnit::Ms][unit_idx];
        let mut f = CaptureFixture::empty();
        f.setting("weight", "nanoseconds")
            .setting("start", "1000000")
            .setting("end", "60000000");

        let mut seen_pids = std::collections::BTreeSet::new();
        let mut dims = Vec::new();
        for (idx, (pid, samples, off_cpus, zones, syscalls)) in proc_specs.into_iter().enumerate() {
            if !seen_pids.insert(pid) {
                continue;
            }
            let proc_id = f.process(pid, Some(&format!("p{pid}")), 1_000_000);
            let tid = f.thread(pid, pid, Some("main"), 1_000_000);
            let module = f.module(&format!("/bin/p{pid}"), None, [u8::try_from(idx).unwrap_or(0); 16], 4096);
            let leaf = f.frame_in(module, &format!("work_{pid}"), Some("app.rs"), 10, None);
            let root = f.frame_in(module, "main", Some("app.rs"), 1, None);
            let stack = f.stack(&[leaf, root]);
            for (ts, weight) in samples {
                f.sample(tid, ts, weight, stack);
            }
            let b = f.builder_mut();
            for (ts, dur, preempted) in off_cpus {
                b.off_cpu(tid, ts, dur, preempted, 0);
            }
            let site = b.site(&format!("span_{pid}"), "app.rs", 20, module, 1);
            for (start, len) in zones {
                b.zone(tid, Zone { start, end: start + len, site, flags: 0, value: NONE });
            }
            for (entered, number, payload) in syscalls {
                let blob = CaptureFixture::syscall_blob(1, 1, &payload);
                b.syscall(
                    Syscall {
                        entered,
                        exited: entered + 1_000,
                        ret: i64::try_from(payload.len()).unwrap_or(0),
                        args: [3, 0x1000, payload.len() as u64, 0, 0, 0],
                        thread: tid,
                        number,
                        stack,
                        captures: NONE,
                        captures_len: 0,
                        abi: 0,
                        outcome: CallOutcome::Returned as u8,
                        flags: 0,
                    },
                    &blob,
                );
            }
            dims.push(DimensionRow {
                process: proc_id,
                name: "service.name".into(),
                value: format!("svc-{pid}"),
            });
        }

        let mut capture = f.finish();
        if unit != TimeUnit::Ns {
            round_capture_times(&mut capture, unit);
        }
        prop_assert_eq!(capture.validate(), Ok(()));

        let data = ChunkData {
            capture: capture.clone(),
            chunks: vec![ChunkRow {
                agent: 3,
                number: 1,
                start: 1_000_000,
                end: 60_000_000,
                sampled_ns: 1_000_000,
                preset: 0,
                time_unit: unit,
                policy: 1,
                rules: "default".into(),
            }],
            dimensions: dims,
            sanitizer_counts: vec![SanitizerCountRow {
                rule: "tokens".into(),
                field: 7,
                fired: sanitizer_fired,
            }],
        };

        let sections = encode_tables(&data, unit, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
        let mut writer = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, 60_000_000, 3);
        writer
            .add_part(&PartSpec {
                org_id: 1,
                project_id: 2,
                starts_at: 1_000_000,
                ends_at: 60_000_000,
                signal: Signal::Profile,
                part: PartKind::Chunks,
                sections,
            })
            .expect("add part");
        let (bytes, _) = writer.finish().expect("finish");

        let reader = ObjectReader::open(&bytes).expect("open");
        let decoded = decode_tables(&reader.part_sections(0, Some(1)).expect("sections")).expect("decode");
        prop_assert_eq!(decoded.capture.validate(), Ok(()));
        prop_assert_eq!(decoded.chunks, data.chunks);
        prop_assert_eq!(decoded.dimensions, data.dimensions);
        prop_assert_eq!(decoded.sanitizer_counts, data.sanitizer_counts);
        prop_assert_eq!(decoded.capture.processes.len(), capture.processes.len());
        prop_assert_eq!(decoded.capture.threads.len(), capture.threads.len());
        prop_assert_eq!(decoded.capture.samples.len(), capture.samples.len());
        prop_assert_eq!(decoded.capture.off_cpu.len(), capture.off_cpu.len());
        prop_assert_eq!(decoded.capture.zones.len(), capture.zones.len());
        prop_assert_eq!(decoded.capture.syscalls.len(), capture.syscalls.len());
        prop_assert_eq!(decoded.capture.syscall_blobs, capture.syscall_blobs);
        if unit == TimeUnit::Ns {
            prop_assert_eq!(decoded.capture.samples, capture.samples);
            prop_assert_eq!(decoded.capture.off_cpu, capture.off_cpu);
            prop_assert_eq!(decoded.capture.zones, capture.zones);
            prop_assert_eq!(decoded.capture.syscalls, capture.syscalls);
        } else {
            let step = unit.nanos();
            for s in &decoded.capture.samples {
                prop_assert_eq!(s.time % step, 0);
            }
            prop_assert_eq!(decoded.capture.samples.weight, capture.samples.weight);
            prop_assert_eq!(
                &decoded.capture.syscalls.number,
                &capture.syscalls.number
            );
            // Interval durations stay exact in nanoseconds even under Us/Ms timestamp rounding.
            for (dec_sc, orig_sc) in decoded.capture.syscalls.iter().zip(&capture.syscalls) {
                prop_assert_eq!(dec_sc.exited - dec_sc.entered, orig_sc.exited - orig_sc.entered);
            }
            for (dec_z, orig_z) in decoded.capture.zones.iter().zip(&capture.zones) {
                prop_assert_eq!(dec_z.end - dec_z.start, orig_z.end - orig_z.start);
            }
            prop_assert_eq!(decoded.capture.off_cpu.duration, capture.off_cpu.duration);
        }
    }

    #[test]
    fn prop_sub_microsecond_durations_survive_time_unit_us_rounding_and_uscopeob_round_trip(
        sample_ts in prop::collection::vec(1_000_000_i64..50_000_000, 1..8),
        sub_us_syscalls in prop::collection::vec((1_000_000_i64..50_000_000, 1_i64..999), 1..8),
        sub_us_zones in prop::collection::vec((1_000_000_i64..50_000_000, 1_i64..999), 1..8),
        sub_us_off_cpu in prop::collection::vec((1_000_000_i64..50_000_000, 1_u64..999), 1..8),
    ) {
        use crate::capture::records::Zone;

        let mut f = CaptureFixture::empty();
        f.process(10, Some("app"), 1_000_000);
        let tid = f.thread(10, 10, Some("main"), 1_000_000);
        let module = f.module("/bin/app", None, [2; 16], 4096);
        let frame = f.frame_in(module, "work", Some("app.rs"), 1, None);
        let stack = f.stack(&[frame]);
        for ts in &sample_ts {
            f.sample(tid, *ts, 1_000_000, stack);
        }
        let b = f.builder_mut();
        let site = b.site("fast_op", "app.rs", 10, module, 1);
        for &(start, dur) in &sub_us_zones {
            b.zone(tid, Zone { start, end: start + dur, site, flags: 0, value: NONE });
        }
        for &(ts, dur) in &sub_us_off_cpu {
            b.off_cpu(tid, ts, dur, false, 0);
        }
        for &(entered, dur) in &sub_us_syscalls {
            b.syscall(
                Syscall {
                    entered,
                    exited: entered + dur,
                    ret: 0,
                    args: [0; 6],
                    thread: tid,
                    number: 1,
                    stack,
                    captures: NONE,
                    captures_len: 0,
                    abi: 0,
                    outcome: CallOutcome::Returned as u8,
                    flags: 0,
                },
                &[],
            );
        }
        let mut capture = f.finish();
        let orig_sc_durs: Vec<i64> = capture.syscalls.iter().map(|s| s.exited - s.entered).collect();
        let orig_zone_durs: Vec<i64> = capture.zones.iter().map(|z| z.end - z.start).collect();
        let orig_off_durs: Vec<u64> = capture.off_cpu.duration.clone();

        round_capture_times(&mut capture, TimeUnit::Us);
        capture.validate().expect("rounded capture must stay valid");
        let after_first = capture.clone();
        round_capture_times(&mut capture, TimeUnit::Us);
        prop_assert_eq!(&capture.zones, &after_first.zones);
        prop_assert_eq!(&capture.syscalls, &after_first.syscalls);
        prop_assert_eq!(&capture.off_cpu, &after_first.off_cpu);
        for s in &capture.samples {
            prop_assert_eq!(s.time % 1_000, 0);
        }
        let data = ChunkData {
            capture,
            chunks: vec![ChunkRow {
                agent: 1,
                number: 1,
                start: 1_000_000,
                end: 60_000_000,
                sampled_ns: 1_000_000,
                preset: 0,
                time_unit: TimeUnit::Us,
                policy: 1,
                rules: String::new(),
            }],
            dimensions: Vec::new(),
            sanitizer_counts: Vec::new(),
        };
        let enc = encode_tables(&data, TimeUnit::Us, DEFAULT_ZSTD_LEVEL, 0).expect("encode");
        let raw: Vec<super::RawSection<'_>> = enc
            .iter()
            .map(|s| super::RawSection {
                kind: s.kind,
                rows: s.rows,
                key: s.key,
                checksum: 0,
                bytes: &s.bytes,
            })
            .collect();
        let dec = decode_tables(&raw).expect("decode");
        for s in &dec.capture.samples {
            prop_assert_eq!(s.time % 1_000, 0);
        }
        let dec_sc_durs: Vec<i64> = dec.capture.syscalls.iter().map(|s| s.exited - s.entered).collect();
        let dec_zone_durs: Vec<i64> = dec.capture.zones.iter().map(|z| z.end - z.start).collect();
        prop_assert_eq!(dec_sc_durs, orig_sc_durs);
        prop_assert_eq!(dec_zone_durs, orig_zone_durs);
        prop_assert_eq!(dec.capture.off_cpu.duration, orig_off_durs);
    }
}

#[test]
fn nested_zones_preserve_parent_containment_and_same_us_off_cpu_never_merges() {
    use crate::capture::Zone;

    let mut f = CaptureFixture::empty();
    f.process(10, Some("app"), 1_000);
    let tid = f.thread(10, 10, Some("main"), 1_000);
    let module = f.module("/bin/app", None, [3; 16], 4096);
    let b = f.builder_mut();
    let site_a = b.site("zone_a", "app.rs", 1, module, 1);
    let site_b = b.site("zone_b", "app.rs", 2, module, 1);
    let site_c = b.site("zone_c", "app.rs", 3, module, 1);

    // Depth 0: A=[1_000, 1_100], B=[1_200, 1_600]; Depth 1 inside B: C=[1_300, 1_400].
    b.zone(
        tid,
        Zone {
            start: 1_000,
            end: 1_100,
            site: site_a,
            flags: 0,
            value: NONE,
        },
    );
    b.zone(
        tid,
        Zone {
            start: 1_200,
            end: 1_600,
            site: site_b,
            flags: 0,
            value: NONE,
        },
    );
    b.zone(
        tid,
        Zone {
            start: 1_300,
            end: 1_400,
            site: site_c,
            flags: 0,
            value: NONE,
        },
    );

    // Two sequential sub-µs off-CPU spans in the same µs bucket (total 200 ns).
    b.off_cpu(tid, 10_000, 100, false, 0);
    b.off_cpu(tid, 10_300, 100, false, 0);

    let mut cap = f.finish();
    round_capture_times(&mut cap, TimeUnit::Us);
    cap.validate().expect("rounded capture must stay valid");

    let by_site = |site: u32| {
        cap.zones
            .iter()
            .find(|z| z.site == site)
            .expect("zone present")
    };
    let za = by_site(site_a);
    let zb = by_site(site_b);
    let zc = by_site(site_c);
    assert_eq!(za.end - za.start, 100);
    assert_eq!(zb.end - zb.start, 400);
    assert_eq!(zc.end - zc.start, 100);
    assert!(
        zb.start <= zc.start && zc.end <= zb.end,
        "child zone C ({:?}..{:?}) must stay nested inside parent zone B ({:?}..{:?}), not drift into A ({:?}..{:?})",
        zc.start,
        zc.end,
        zb.start,
        zb.end,
        za.start,
        za.end,
    );
    assert!(za.end <= zb.start);

    // Off-CPU spans must not collapse onto the same start time and merge away half their time.
    let o0_end = cap.off_cpu.time[0].saturating_add_unsigned(cap.off_cpu.duration[0]);
    assert!(
        o0_end <= cap.off_cpu.time[1],
        "same-us off-cpu spans must stay non-overlapping: [{}, {}] vs [{}, {}]",
        cap.off_cpu.time[0],
        o0_end,
        cap.off_cpu.time[1],
        cap.off_cpu.time[1].saturating_add_unsigned(cap.off_cpu.duration[1]),
    );
    let total_off_cpu: u64 = crate::analysis::off_cpu(
        &cap,
        &crate::analysis::Query {
            range: Some((0, 20_000)),
            ..crate::analysis::Query::default()
        },
        1,
    )
    .iter()
    .flat_map(|lane| lane.preempted.iter().chain(lane.blocked.iter()))
    .sum();
    assert_eq!(total_off_cpu, 200);

    // Idempotence: a second rounding pass must be a no-op.
    let after_first = cap.clone();
    round_capture_times(&mut cap, TimeUnit::Us);
    assert_eq!(cap.zones, after_first.zones);
    assert_eq!(cap.off_cpu, after_first.off_cpu);
}

#[test]
fn multi_range_same_depth_zones_preserve_parent_containment() {
    use crate::capture::{Zone, ZoneRange};

    let mut f = CaptureFixture::empty();
    f.process(10, Some("app"), 1_000);
    let tid = f.thread(10, 10, Some("main"), 1_000);
    let module = f.module("/bin/app", None, [3; 16], 4096);
    let b = f.builder_mut();
    let site_parent_a = b.site("parent_1", "app.rs", 1, module, 1);
    let site_parent_b = b.site("parent_2", "app.rs", 2, module, 1);
    let site_child = b.site("child_1", "app.rs", 3, module, 1);

    // Build a valid capture first, then split depth-0 into two ZoneRanges for the same thread
    // (as happens when segments are combined) so child_1 at depth 1 belongs to the first range.
    b.zone(
        tid,
        Zone {
            start: 1_000,
            end: 1_100,
            site: site_parent_a,
            flags: 0,
            value: NONE,
        },
    );
    b.zone(
        tid,
        Zone {
            start: 1_200,
            end: 1_600,
            site: site_parent_a,
            flags: 0,
            value: NONE,
        },
    );
    b.zone(
        tid,
        Zone {
            start: 1_300,
            end: 1_400,
            site: site_child,
            flags: 0,
            value: NONE,
        },
    );
    b.zone(
        tid,
        Zone {
            start: 5_200,
            end: 5_600,
            site: site_parent_b,
            flags: 0,
            value: NONE,
        },
    );

    let mut cap = f.finish();
    // Split depth-0's single range (3 zones: [0..3)) into two depth-0 ranges: [0..2) and [2..3),
    // leaving depth-1's range [3..4) referencing child_1 inside parent [1_200, 1_600] (range 1).
    assert_eq!(cap.zone_ranges.len(), 2);
    let d0_thread = cap.zone_ranges.thread[0];
    let d1_start = cap.zone_ranges.start[1];
    let d1_count = cap.zone_ranges.count[1];
    cap.zone_ranges.clear();
    cap.zone_ranges.push(ZoneRange {
        thread: d0_thread,
        depth: 0,
        start: 0,
        count: 2,
    });
    cap.zone_ranges.push(ZoneRange {
        thread: d0_thread,
        depth: 0,
        start: 2,
        count: 1,
    });
    cap.zone_ranges.push(ZoneRange {
        thread: d0_thread,
        depth: 1,
        start: d1_start,
        count: d1_count,
    });

    round_capture_times(&mut cap, TimeUnit::Us);
    let p_b = cap.zones.get(1).unwrap();
    let c_1 = cap.zones.get(d1_start as usize).unwrap();
    assert!(
        p_b.start <= c_1.start && c_1.end <= p_b.end,
        "child ({}..{}) must stay inside first-range parent ({}..{}) when depth 0 spans multiple ZoneRanges",
        c_1.start,
        c_1.end,
        p_b.start,
        p_b.end,
    );
}

#[test]
#[ignore = "manual performance benchmark: run with --release -- --ignored --nocapture"]
fn bench_round_and_encode_us_vs_ns() {
    use crate::capture::{Syscall, Zone};

    let mut f = CaptureFixture::empty();
    f.process(10, Some("app"), 1_000);
    let tid = f.thread(10, 10, Some("worker"), 1_000);
    let module = f.module("/bin/app", None, [4; 16], 4096);
    let b = f.builder_mut();
    let sites: Vec<u32> = (0..16_u32)
        .map(|i| b.site(&format!("zone_{i}"), "app.rs", i + 1, module, 1))
        .collect();

    let mut t = 10_000_000_i64;
    for i in 0..20_000_usize {
        let s0 = t + i64::try_from(i % 900).unwrap();
        for (start, end, site) in [
            (s0, s0 + 5_000, sites[i % 16]),
            (s0 + 400, s0 + 1_800, sites[(i + 1) % 16]),
            (s0 + 500, s0 + 900, sites[(i + 2) % 16]),
        ] {
            b.zone(
                tid,
                Zone {
                    start,
                    end,
                    site,
                    flags: 0,
                    value: NONE,
                },
            );
        }
        b.syscall(
            Syscall {
                thread: tid,
                entered: s0 + 100,
                exited: s0 + 350,
                stack: NONE,
                number: 0,
                abi: 0,
                flags: 0,
                ret: 0,
                args: [0; 6],
                captures: 0,
                captures_len: 0,
                outcome: CallOutcome::Returned as u8,
            },
            &[],
        );
        b.off_cpu(tid, s0 + 2_000, 450, false, 0);
        t += 10_000;
    }
    let cap = f.finish();

    let mut cap_us = cap.clone();
    let t0 = std::time::Instant::now();
    round_capture_times(&mut cap_us, TimeUnit::Us);
    let round_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let make_chunk = |c: crate::capture::Capture, time_unit: TimeUnit| ChunkData {
        capture: c,
        chunks: vec![ChunkRow {
            agent: 1,
            number: 1,
            start: 10_000_000,
            end: t,
            sampled_ns: 0,
            preset: 0,
            time_unit,
            policy: 0,
            rules: String::new(),
        }],
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };
    let nanosecond_chunk = make_chunk(cap.clone(), TimeUnit::Ns);
    let microsecond_chunk = make_chunk(cap, TimeUnit::Us);

    let t1 = std::time::Instant::now();
    let nanosecond_secs =
        encode_tables(&nanosecond_chunk, TimeUnit::Ns, DEFAULT_ZSTD_LEVEL, 0).unwrap();
    let nanosecond_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let nanosecond_bytes: usize = nanosecond_secs.iter().map(|s| s.bytes.len()).sum();

    let t2 = std::time::Instant::now();
    let microsecond_secs =
        encode_tables(&microsecond_chunk, TimeUnit::Us, DEFAULT_ZSTD_LEVEL, 0).unwrap();
    let microsecond_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let microsecond_bytes: usize = microsecond_secs.iter().map(|s| s.bytes.len()).sum();

    #[expect(clippy::cast_precision_loss, reason = "benchmark output only")]
    let savings_pct = (1.0 - microsecond_bytes as f64 / nanosecond_bytes as f64) * 100.0;
    eprintln!(
        "round_capture_times(60k zones + 20k syscalls + 20k off_cpu): {round_ms:.2}ms | encode Ns: {nanosecond_bytes} B ({nanosecond_ms:.2}ms) | encode Us: {microsecond_bytes} B ({microsecond_ms:.2}ms, {savings_pct:.1}% smaller)",
    );
}
