use foldhash::HashMap;

use super::super::codec::{
    Coding, NO_KEY_COLUMN, SectionWriter, WHOLE_SECTION_GROUP,
    delta_by_key_encode_u64_with_scratch, delta_encode_i64, encode_dict_u64,
    encode_sparse_histograms, encode_words, zigzag_encode,
};
use super::super::{DEFAULT_PAGE_ROWS, EncodedSection, ObjectError, SectionKind, TimeUnit};
use super::{
    NOTE_BLOBS_ARGUMENT, TABLE_VERSION, add_delta_u64_col, add_plain_u64_col, add_u64_col,
    count_u32, remap_stack,
};
use crate::capture::Capture;
use crate::capture::records::{CaptureRef, Syscall, UNSEEN, captures_iter};
use crate::syscalls::{CaptureState, ReadAt};

/// Encodes syscalls grouped per page by `(abi, number)` for tighter per-syscall
/// delta compression, preserving chronology in an `order` column.
///
/// Pages with at least 1024 rows split syscall arguments into a second frame so
/// summary scans can skip decompressing arguments.
#[expect(
    clippy::too_many_lines,
    reason = "encodes paged grouped syscall columns with core vs args framing"
)]
pub(super) fn encode_syscalls(
    capture: &Capture,
    old_to_dfs: Option<&[u32]>,
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
) -> Result<EncodedSection, ObjectError> {
    let total = capture.syscalls.len();
    let first_time = capture
        .syscalls
        .iter()
        .find_map(|c| {
            let t = if c.exited.get() != UNSEEN {
                c.exited.get()
            } else if c.entered.get() != UNSEEN {
                c.entered.get()
            } else {
                return None;
            };
            Some(time_unit.to_units(t))
        })
        .unwrap_or(0);

    let mut w = SectionWriter::new(
        SectionKind::Syscalls,
        TABLE_VERSION,
        time_unit,
        count_u32(total)?,
        first_time,
        zstd_level,
    );

    let mut delta_scratch: Vec<u64> = Vec::new();
    let mut page_start = 0_usize;
    while page_start < total {
        let page_end = (page_start + DEFAULT_PAGE_ROWS).min(total);
        let page_rows = &capture.syscalls[page_start..page_end];

        let mut kind_to_slot: HashMap<(u8, u16), usize> = HashMap::default();
        let mut group_keys: Vec<(u8, u16)> = Vec::new();
        let mut group_rows: Vec<Vec<&Syscall>> = Vec::new();
        let mut row_slots = Vec::with_capacity(page_rows.len());
        let mut min_t = i64::MAX;
        let mut max_t = i64::MIN;
        let mut exit_times = Vec::with_capacity(page_rows.len());
        let mut prev_exit = first_time;

        for call in page_rows {
            let nr = u16::try_from(call.number.get())
                .map_err(|_| ObjectError::Layout("syscall number exceeds u16".into()))?;
            let gk = (call.abi, nr);
            let slot = *kind_to_slot.entry(gk).or_insert_with(|| {
                let s = group_keys.len();
                group_keys.push(gk);
                group_rows.push(Vec::new());
                s
            });
            row_slots.push(slot);
            group_rows[slot].push(call);

            // Substitute `entered` (or `prev_exit`) when `exited == UNSEEN` so delta
            // coding stays near zero; a 2-bit `unseen` mask column restores `UNSEEN`.
            let exited_raw = call.exited.get();
            let entered_raw = call.entered.get();
            let raw_t = if exited_raw != UNSEEN {
                Some(exited_raw)
            } else if entered_raw != UNSEEN {
                Some(entered_raw)
            } else {
                None
            };
            let t = raw_t.map_or(prev_exit, |rt| {
                let u = time_unit.to_units(rt);
                let decoded_t = time_unit.to_nanos(u);
                min_t = min_t.min(decoded_t);
                max_t = max_t.max(decoded_t);
                u
            });
            if entered_raw != UNSEEN {
                let decoded_entered = time_unit.to_nanos(time_unit.to_units(entered_raw));
                min_t = min_t.min(decoded_entered);
                max_t = max_t.max(decoded_entered);
            }
            exit_times.push(t);
            prev_exit = t;
        }
        if min_t > max_t {
            min_t = 0;
            max_t = 0;
        }

        // Deterministic sorted group order by `(abi, nr)`.
        let mut sorted_slots: Vec<usize> = (0..group_keys.len()).collect();
        sorted_slots.sort_unstable_by_key(|&s| group_keys[s]);
        let mut slot_to_group = vec![0_u64; group_keys.len()];
        for (gi, &slot) in sorted_slots.iter().enumerate() {
            slot_to_group[slot] = gi as u64;
        }
        let order: Vec<u64> = row_slots.iter().map(|&s| slot_to_group[s]).collect();

        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 0, &order)?;
        let exit_deltas = delta_encode_i64(&exit_times, first_time);
        if time_unit == TimeUnit::Ns {
            w.add_binned_2b(WHOLE_SECTION_GROUP, 1, &exit_deltas)?;
        } else {
            add_u64_col(
                &mut w,
                WHOLE_SECTION_GROUP,
                1,
                Coding::VarintPlain,
                NO_KEY_COLUMN,
                &exit_deltas,
            )?;
        }

        let mut pending_args: Vec<(u16, Vec<u32>, Vec<Vec<u64>>)> =
            Vec::with_capacity(sorted_slots.len());

        for slot in sorted_slots {
            let (abi, nr) = group_keys[slot];
            let rows = std::mem::take(&mut group_rows[slot]);
            let g = w.add_group(abi, u8::MAX, nr, count_u32(rows.len())?)?;
            let mut arg_count = 0_usize;
            for call in &rows {
                for idx in (arg_count..6).rev() {
                    if call.args[idx].get() != 0 {
                        arg_count = idx + 1;
                        break;
                    }
                }
                if arg_count == 6 {
                    break;
                }
            }

            let n = rows.len();
            let mut durations = Vec::with_capacity(n);
            let mut threads_u32 = Vec::with_capacity(n);
            let mut threads = Vec::with_capacity(n);
            let mut rets = Vec::with_capacity(n);
            let mut stacks = Vec::with_capacity(n);
            let mut cap_lens = Vec::with_capacity(n);
            let mut outcomes = Vec::with_capacity(n);
            let mut flags = Vec::with_capacity(n);
            let mut unseen: Vec<u64> = Vec::new();
            let mut any_unseen = false;
            let mut args: Vec<Vec<u64>> = (0..arg_count).map(|_| Vec::with_capacity(n)).collect();

            for (row_i, call) in rows.iter().enumerate() {
                let entered = call.entered.get();
                let exited = call.exited.get();
                let mask = u8::from(entered == UNSEEN) | (u8::from(exited == UNSEEN) << 1);
                if mask != 0 {
                    if !any_unseen {
                        any_unseen = true;
                        unseen.resize(n, 0);
                    }
                    unseen[row_i] = u64::from(mask);
                }
                let dur = if mask == 0 {
                    time_unit
                        .to_units(exited)
                        .wrapping_sub(time_unit.to_units(entered))
                } else {
                    0
                };
                durations.push(zigzag_encode(dur));
                let tid = call.thread.get();
                threads_u32.push(tid);
                threads.push(u64::from(tid));
                rets.push(call.ret.get().cast_unsigned());
                stacks.push(u64::from(remap_stack(call.stack.get(), old_to_dfs)));
                cap_lens.push(u64::from(call.captures_len.get()));
                outcomes.push(u64::from(call.outcome));
                flags.push(u64::from(call.flags));
                for (i, col) in args.iter_mut().enumerate() {
                    col.push(call.args[i].get());
                }
            }

            if time_unit == TimeUnit::Ns {
                w.add_binned_2b(g, 0, &durations)?;
            } else {
                add_plain_u64_col(&mut w, g, 0, &durations)?;
            }
            add_plain_u64_col(&mut w, g, 1, &threads)?;
            let rets_enc =
                delta_by_key_encode_u64_with_scratch(&rets, &threads_u32, &mut delta_scratch);
            add_u64_col(&mut w, g, 2, Coding::VarintDeltaByKey, 1, &rets_enc)?;
            let stacks_enc =
                delta_by_key_encode_u64_with_scratch(&stacks, &threads_u32, &mut delta_scratch);
            add_u64_col(&mut w, g, 3, Coding::VarintDeltaByKey, 1, &stacks_enc)?;
            add_plain_u64_col(&mut w, g, 4, &cap_lens)?;
            add_plain_u64_col(&mut w, g, 5, &outcomes)?;
            add_plain_u64_col(&mut w, g, 6, &flags)?;
            if any_unseen {
                add_plain_u64_col(&mut w, g, 7, &unseen)?;
            }

            if !args.is_empty() {
                pending_args.push((g, threads_u32, args));
            }
        }

        let split_args_frame = page_rows.len() >= 1024 && !pending_args.is_empty();
        if split_args_frame {
            w.next_frame()?;
        }
        for (g, threads_u32, args) in pending_args {
            for (i, col) in args.iter().enumerate() {
                let col_id = u8::try_from(10 + i).unwrap_or(15);
                let col_enc =
                    delta_by_key_encode_u64_with_scratch(col, &threads_u32, &mut delta_scratch);
                add_u64_col(&mut w, g, col_id, Coding::VarintDeltaByKey, 1, &col_enc)?;
            }
        }

        w.finish_page(min_t, max_t, count_u32(page_rows.len())?)?;
        page_start = page_end;
    }

    w.finish_paged(key)
}

const SYSCALL_BLOBS_PAGE_BYTES: usize = 16 * 1024 * 1024;

#[expect(
    clippy::too_many_arguments,
    reason = "flushes one accumulated page of zero-copy syscall blob captures"
)]
fn flush_syscall_blob_page<'a>(
    w: &mut SectionWriter,
    call_start: usize,
    call_end: usize,
    call_counts: &mut Vec<u64>,
    call_arg_slots: &mut Vec<usize>,
    group_keys: &mut Vec<(u8, u16, u8)>,
    group_caps: &mut Vec<Vec<CaptureRef<'a>>>,
    slot_map: &mut HashMap<(u8, u16, u8), usize>,
    page_notes: &mut Vec<&'a [u8]>,
) -> Result<(), ObjectError> {
    let mut sorted_slots: Vec<usize> = (0..group_keys.len()).collect();
    sorted_slots.sort_unstable_by_key(|&s| group_keys[s]);
    let mut slot_to_group = vec![0_u64; group_keys.len()];
    for (gi, &slot) in sorted_slots.iter().enumerate() {
        slot_to_group[slot] = gi as u64;
    }
    let order: Vec<u64> = call_arg_slots.iter().map(|&s| slot_to_group[s]).collect();
    let page_captures = call_arg_slots.len();

    add_plain_u64_col(w, WHOLE_SECTION_GROUP, 0, call_counts)?;
    add_plain_u64_col(w, WHOLE_SECTION_GROUP, 1, &order)?;

    for slot in sorted_slots {
        let (abi, nr, arg) = group_keys[slot];
        let caps = &group_caps[slot];
        let g = w.add_group(abi, arg, nr, count_u32(caps.len())?)?;
        let mut headers = Vec::with_capacity(caps.len());
        let mut wanted = Vec::with_capacity(caps.len());
        let mut lengths = Vec::with_capacity(caps.len());
        let mut total_bytes = 0_usize;
        let first_len = caps.first().map_or(0, |c| c.bytes.len());
        let mut all_same_len = first_len > 0 && first_len.is_multiple_of(8);

        for cap in caps {
            let when = match cap.when {
                ReadAt::Entry => 0_u64,
                ReadAt::Exit => 1_u64,
            };
            let (state, want) = match cap.state {
                CaptureState::Complete => (0_u64, 0_u64),
                CaptureState::Truncated { wanted } => (1_u64, u64::from(wanted)),
                CaptureState::Unreadable => (2_u64, 0_u64),
                CaptureState::NotRequested => (3_u64, 0_u64),
            };
            let blen = cap.bytes.len();
            if blen != first_len {
                all_same_len = false;
            }
            total_bytes += blen;
            headers.push(u64::from(cap.arg) | (when << 8) | (state << 16));
            wanted.push(want);
            lengths.push(blen as u64);
        }

        w.add_column_owned(
            g,
            0,
            Coding::DictVarint,
            NO_KEY_COLUMN,
            encode_dict_u64(&headers),
        )?;
        add_plain_u64_col(w, g, 1, &wanted)?;
        add_plain_u64_col(w, g, 2, &lengths)?;

        if all_same_len {
            let refs: Vec<&[u8]> = caps.iter().map(|c| c.bytes).collect();
            let transposed = encode_words(&refs, first_len);
            w.add_column_owned(g, 3, Coding::Words, NO_KEY_COLUMN, transposed)?;
        } else {
            let mut joined = Vec::with_capacity(total_bytes);
            for cap in caps {
                joined.extend_from_slice(cap.bytes);
            }
            w.add_column_owned(g, 3, Coding::Bytes, NO_KEY_COLUMN, joined)?;
        }
    }

    if !page_notes.is_empty() {
        let g = w.add_group(0, NOTE_BLOBS_ARGUMENT, 0, count_u32(page_notes.len())?)?;
        let lengths: Vec<u64> = page_notes.iter().map(|b| b.len() as u64).collect();
        let mut joined = Vec::with_capacity(page_notes.iter().map(|b| b.len()).sum());
        for blob in page_notes.iter() {
            joined.extend_from_slice(blob);
        }
        add_plain_u64_col(w, g, 0, &lengths)?;
        w.add_column_owned(g, 1, Coding::Bytes, NO_KEY_COLUMN, joined)?;
    }

    let min_k = i64::try_from(call_start)
        .map_err(|_| ObjectError::Limit("syscall call index exceeds i64"))?;
    let max_k = i64::try_from(call_end)
        .map_err(|_| ObjectError::Limit("syscall call index exceeds i64"))?;
    w.finish_page(min_k, max_k, count_u32(page_captures)?)?;

    call_counts.clear();
    call_arg_slots.clear();
    group_keys.clear();
    group_caps.clear();
    slot_map.clear();
    page_notes.clear();
    Ok(())
}

/// Encodes per-argument capture blobs alongside `SyscallNote` blobs,
/// multiplexing note blobs into the same section under `NOTE_BLOBS_ARGUMENT`
/// (`u8::MAX`).
///
/// Streams zero-copy `CaptureRef` slices directly from `capture.syscall_blobs`
/// page-by-page without allocating per-capture `Arc<[u8]>` buffers.
#[expect(
    clippy::too_many_lines,
    reason = "encodes paged grouped syscall capture blobs and note blobs"
)]
pub(super) fn encode_syscall_blobs(
    capture: &Capture,
    zstd_level: i32,
    key: u64,
) -> Result<EncodedSection, ObjectError> {
    let mut w = SectionWriter::new(
        SectionKind::SyscallBlobs,
        TABLE_VERSION,
        TimeUnit::Ns,
        0,
        0,
        zstd_level,
    );

    let mut call_counts = Vec::with_capacity(capture.syscalls.len().min(DEFAULT_PAGE_ROWS));
    let mut call_arg_slots = Vec::new();
    let mut group_keys: Vec<(u8, u16, u8)> = Vec::new();
    let mut group_caps: Vec<Vec<CaptureRef<'_>>> = Vec::new();
    let mut slot_map: HashMap<(u8, u16, u8), usize> = HashMap::default();
    let mut page_notes: Vec<&[u8]> = Vec::new();
    let mut page_bytes = 0_usize;
    let mut page_call_start = 0_usize;
    let mut emitted_any = false;
    let mut call_buf: Vec<CaptureRef<'_>> = Vec::with_capacity(8);

    for (call_idx, call) in capture.syscalls.iter().enumerate() {
        let bytes = capture.blob(call.captures.get(), call.captures_len.get());
        call_buf.clear();
        let (abi, nr, est_bytes) = if bytes.is_empty() {
            (call.abi, 0_u16, 10_usize)
        } else {
            let nr = u16::try_from(call.number.get())
                .map_err(|_| ObjectError::Layout("syscall number exceeds u16".into()))?;
            let mut est = 16_usize;
            for item in captures_iter(bytes) {
                let cap = item.ok_or_else(|| {
                    ObjectError::Capture("malformed syscall capture bytes".into())
                })?;
                est = est.saturating_add(cap.bytes.len().saturating_add(48));
                call_buf.push(cap);
            }
            (call.abi, nr, est)
        };

        if !call_counts.is_empty()
            && (page_bytes.saturating_add(est_bytes) > SYSCALL_BLOBS_PAGE_BYTES
                || call_counts.len() >= DEFAULT_PAGE_ROWS)
        {
            flush_syscall_blob_page(
                &mut w,
                page_call_start,
                call_idx,
                &mut call_counts,
                &mut call_arg_slots,
                &mut group_keys,
                &mut group_caps,
                &mut slot_map,
                &mut page_notes,
            )?;
            page_call_start = call_idx;
            page_bytes = 0;
            emitted_any = true;
        }
        call_counts.push(call_buf.len() as u64);
        for &cap in &call_buf {
            let gk = (abi, nr, cap.arg);
            let slot = *slot_map.entry(gk).or_insert_with(|| {
                let s = group_keys.len();
                group_keys.push(gk);
                group_caps.push(Vec::new());
                s
            });
            call_arg_slots.push(slot);
            group_caps[slot].push(cap);
        }
        page_bytes = page_bytes.saturating_add(est_bytes);
    }

    let total_calls = capture.syscalls.len();
    for note in &capture.syscall_notes {
        let blob = capture.blob(note.blob.get(), note.blob_len.get());
        if blob.is_empty() {
            continue;
        }
        let est_bytes = blob.len().saturating_add(16);
        if (!call_counts.is_empty() || !page_notes.is_empty())
            && page_bytes.saturating_add(est_bytes) > SYSCALL_BLOBS_PAGE_BYTES
        {
            flush_syscall_blob_page(
                &mut w,
                page_call_start,
                total_calls,
                &mut call_counts,
                &mut call_arg_slots,
                &mut group_keys,
                &mut group_caps,
                &mut slot_map,
                &mut page_notes,
            )?;
            page_call_start = total_calls;
            page_bytes = 0;
            emitted_any = true;
        }
        page_notes.push(blob);
        page_bytes = page_bytes.saturating_add(est_bytes);
    }

    if !call_counts.is_empty() || !page_notes.is_empty() || !emitted_any {
        flush_syscall_blob_page(
            &mut w,
            page_call_start,
            total_calls,
            &mut call_counts,
            &mut call_arg_slots,
            &mut group_keys,
            &mut group_caps,
            &mut slot_map,
            &mut page_notes,
        )?;
    }

    w.finish_paged(key)
}

#[expect(
    clippy::too_many_lines,
    reason = "encodes sorted sparse syscall stats and paired errnos together"
)]
pub(super) fn encode_syscall_stats_and_errnos(
    capture: &Capture,
    zstd_level: i32,
    key: u64,
) -> Result<(Option<EncodedSection>, Option<EncodedSection>), ObjectError> {
    let stats_section = if capture.syscall_stats.is_empty() {
        None
    } else {
        let mut order: Vec<usize> = (0..capture.syscall_stats.len()).collect();
        order.sort_by_key(|&i| {
            let r = &capture.syscall_stats[i];
            (r.abi, r.number.get(), r.process.get(), r.thread.get())
        });

        let mut w = SectionWriter::new(
            SectionKind::SyscallStats,
            TABLE_VERSION,
            TimeUnit::Ns,
            count_u32(order.len())?,
            0,
            zstd_level,
        );

        let mut calls = Vec::with_capacity(order.len());
        let mut errors = Vec::with_capacity(order.len());
        let mut timed = Vec::with_capacity(order.len());
        let mut total_ns = Vec::with_capacity(order.len());
        let mut min_ns = Vec::with_capacity(order.len());
        let mut max_ns = Vec::with_capacity(order.len());
        let mut bytes = Vec::with_capacity(order.len());
        let mut procs = Vec::with_capacity(order.len());
        let mut threads = Vec::with_capacity(order.len());
        let mut nums = Vec::with_capacity(order.len());
        let mut ecounts = Vec::with_capacity(order.len());
        let mut abis = Vec::with_capacity(order.len());
        let mut hists = Vec::with_capacity(order.len());

        for &idx in &order {
            let r = &capture.syscall_stats[idx];
            calls.push(r.calls.get());
            errors.push(r.errors.get());
            timed.push(r.timed.get());
            total_ns.push(r.total_ns.get());
            min_ns.push(r.min_ns.get());
            max_ns.push(r.max_ns.get());
            bytes.push(r.bytes.get());
            procs.push(u64::from(r.process.get()));
            threads.push(u64::from(r.thread.get()));
            nums.push(u64::from(r.number.get()));
            ecounts.push(u64::from(r.errno_count.get()));
            abis.push(u64::from(r.abi));
            let mut h = [0_u64; crate::syscalls::stats::BUCKETS];
            for (slot, val) in h.iter_mut().zip(&r.log2_ns) {
                *slot = val.get();
            }
            hists.push(h);
        }

        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 0, &calls)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 1, &errors)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 2, &timed)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 3, &total_ns)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 4, &min_ns)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 5, &max_ns)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 6, &bytes)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 7, &procs)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 8, &threads)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 9, &nums)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 10, &ecounts)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 11, &abis)?;
        w.add_column_owned(
            WHOLE_SECTION_GROUP,
            12,
            Coding::SparseHistogram40,
            NO_KEY_COLUMN,
            encode_sparse_histograms(&hists),
        )?;

        let mut reordered_errnos = Vec::new();
        for &idx in &order {
            let r = &capture.syscall_stats[idx];
            let start = r.errnos.get() as usize;
            let count = r.errno_count.get() as usize;
            if let Some(slice) = capture.syscall_errnos.get(start..start + count) {
                reordered_errnos.extend_from_slice(slice);
            }
        }

        let errnos_section = if reordered_errnos.is_empty() {
            None
        } else {
            let mut ew = SectionWriter::new(
                SectionKind::SyscallErrnos,
                TABLE_VERSION,
                TimeUnit::Ns,
                count_u32(reordered_errnos.len())?,
                0,
                zstd_level,
            );
            let counts: Vec<u64> = reordered_errnos.iter().map(|r| r.count.get()).collect();
            let errnos: Vec<u64> = reordered_errnos
                .iter()
                .map(|r| u64::from(r.errno.get()))
                .collect();
            add_delta_u64_col(&mut ew, WHOLE_SECTION_GROUP, 0, &counts)?;
            add_plain_u64_col(&mut ew, WHOLE_SECTION_GROUP, 1, &errnos)?;
            Some(ew.finish(key)?)
        };

        return Ok((Some(w.finish(key)?), errnos_section));
    };

    let errnos_section = if capture.syscall_errnos.is_empty() {
        None
    } else {
        let mut ew = SectionWriter::new(
            SectionKind::SyscallErrnos,
            TABLE_VERSION,
            TimeUnit::Ns,
            count_u32(capture.syscall_errnos.len())?,
            0,
            zstd_level,
        );
        let counts: Vec<u64> = capture
            .syscall_errnos
            .iter()
            .map(|r| r.count.get())
            .collect();
        let errnos: Vec<u64> = capture
            .syscall_errnos
            .iter()
            .map(|r| u64::from(r.errno.get()))
            .collect();
        add_delta_u64_col(&mut ew, WHOLE_SECTION_GROUP, 0, &counts)?;
        add_plain_u64_col(&mut ew, WHOLE_SECTION_GROUP, 1, &errnos)?;
        Some(ew.finish(key)?)
    };

    Ok((stats_section, errnos_section))
}
