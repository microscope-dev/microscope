//! Verbatim section re-sanitization, cleanliness checks, and POST metadata decoding.

use microscope_capture::capture::Capture;
use microscope_capture::capture::records::{NONE, captures_iter};
use microscope_capture::object::{
    DecodeBudget, DimensionRow, EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError,
    RawSection, SectionKind, SectionReader, TimeUnit, decode_tables, encode_tables,
};

use super::super::{FieldClass, Fields, Outcome, Sanitizer, Tally};
use super::{
    arg_setting_suffix, capture_field_class, dimension_field_class, sanitize_chunk,
    setting_field_class,
};

/// Re-sanitizes encoded sections under `sanitizer`, returning `(sections, true)`
/// verbatim when no rule would change any byte.
///
/// Probes `Strings`, `Dimensions`, and `SyscallBlobs` first to avoid full
/// table decode and re-encode on already-clean posts.
#[expect(
    clippy::too_many_lines,
    reason = "probes Strings and decoded SyscallBlobs payloads before choosing verbatim passthrough vs full fallback"
)]
pub fn re_sanitize_sections_verbatim(
    raw_sections: &[RawSection<'_>],
    sanitizer: &Sanitizer,
    zstd_level: i32,
) -> Result<(Vec<EncodedSection>, bool), ObjectError> {
    const NOTE_BLOBS_ARGUMENT: u8 = u8::MAX;

    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    let mut seen_kinds = std::collections::BTreeSet::new();
    for sec in raw_sections {
        if !seen_kinds.insert(sec.kind) {
            return Err(ObjectError::Layout(format!(
                "duplicate section kind {:?}",
                sec.kind
            )));
        }
    }
    let mut general_field_classes: Vec<FieldClass> = Vec::with_capacity(8);
    if seen_kinds.contains(&SectionKind::Settings) || seen_kinds.contains(&SectionKind::Dimensions)
    {
        general_field_classes.push(FieldClass::ProcessArgs);
    }
    if seen_kinds.contains(&SectionKind::Modules)
        || seen_kinds.contains(&SectionKind::Settings)
        || seen_kinds.contains(&SectionKind::Dimensions)
    {
        general_field_classes.push(FieldClass::ModulePath);
    }
    if seen_kinds.contains(&SectionKind::Processes) || seen_kinds.contains(&SectionKind::Dimensions)
    {
        general_field_classes.push(FieldClass::ProcessName);
    }
    if seen_kinds.contains(&SectionKind::Threads) {
        general_field_classes.push(FieldClass::ThreadName);
    }
    if seen_kinds.contains(&SectionKind::Lines)
        || seen_kinds.contains(&SectionKind::Functions)
        || seen_kinds.contains(&SectionKind::Sites)
    {
        general_field_classes.push(FieldClass::SourcePath);
    }
    if seen_kinds.contains(&SectionKind::SyscallNotes) {
        general_field_classes.push(FieldClass::SyscallPath);
    }
    if seen_kinds.contains(&SectionKind::Dimensions) {
        general_field_classes.push(FieldClass::SyscallString);
    }
    let general_string_fields = Fields::of(&general_field_classes);
    let zone_fields = Fields::of(&[FieldClass::ZoneText]);
    let marker_fields = Fields::of(&[FieldClass::MarkerText]);
    let has_settings = seen_kinds.contains(&SectionKind::Settings);
    let has_zone_sections = seen_kinds.contains(&SectionKind::Zones)
        || seen_kinds.contains(&SectionKind::Sites)
        || seen_kinds.contains(&SectionKind::Tasks);
    let has_marker_sections = seen_kinds.contains(&SectionKind::Markers);
    let mut needs_rewrite = false;

    let mut strings_pool_buf: Option<Vec<u8>> = None;
    let mut zone_active_rules: Vec<usize> = Vec::new();
    let mut marker_active_rules: Vec<usize> = Vec::new();

    for sec in raw_sections {
        if sec.kind == SectionKind::Strings {
            let reader = SectionReader::open_budgeted(sec.bytes, SectionKind::Strings, &budget)?;
            if reader.version != microscope_capture::object::TABLE_VERSION {
                return Err(ObjectError::UnknownValue {
                    what: "table section version",
                    value: u64::from(reader.version),
                });
            }
            if reader.page_count() != 1 {
                needs_rewrite = true;
                break;
            }
            let page = reader.read_single_page()?;
            let col = page.column(microscope_capture::object::codec::WHOLE_SECTION_GROUP, 0)?;
            if col.coding != microscope_capture::object::Coding::Bytes {
                return Err(ObjectError::Layout(
                    "strings column must use Bytes coding".into(),
                ));
            }
            let pool = &col.data;
            if !microscope_primitives::strings::valid_pool(pool, true) {
                return Err(ObjectError::Capture(
                    "string pool is not NUL-terminated UTF-8".into(),
                ));
            }
            let active_rules = sanitizer.active_rules_for_pool_fields(pool, general_string_fields);
            if has_zone_sections {
                zone_active_rules = sanitizer.active_rules_for_pool_fields(pool, zone_fields);
            }
            if has_marker_sections {
                marker_active_rules = sanitizer.active_rules_for_pool_fields(pool, marker_fields);
            }
            if !zone_active_rules.is_empty() || !marker_active_rules.is_empty() {
                strings_pool_buf = Some(pool.to_vec());
            }
            let has_json_array = has_settings && memchr::memchr(b'[', pool).is_some();
            if !active_rules.is_empty() || has_json_array {
                let mut probe = Tally::default();
                let mut off = 0_usize;
                while off < pool.len() {
                    let end = memchr::memchr(0, &pool[off..]).map_or(pool.len(), |r| off + r);
                    let raw_str = &pool[off..end];
                    off = end + 1;
                    if raw_str.is_empty() {
                        continue;
                    }
                    if has_json_array {
                        let trimmed = raw_str
                            .iter()
                            .position(|&b| !b.is_ascii_whitespace())
                            .map_or(&[][..], |idx| &raw_str[idx..]);
                        if trimmed.starts_with(b"[")
                            && (trimmed.starts_with(b"[\"")
                                || trimmed.get(1..).is_some_and(|t| {
                                    t.iter().find(|&&b| !b.is_ascii_whitespace()) == Some(&b'"')
                                }))
                            && let Ok(text) = std::str::from_utf8(raw_str)
                            && let Ok(args) = serde_json::from_str::<Vec<String>>(text)
                        {
                            let changed = match sanitizer.args(&args, &mut probe) {
                                Outcome::Kept => false,
                                Outcome::Replaced(out) => out != args,
                                Outcome::DropField | Outcome::DropRecord => true,
                            };
                            if changed {
                                needs_rewrite = true;
                                break;
                            }
                        }
                    }
                    if active_rules.is_empty() {
                        continue;
                    }
                    if has_settings
                        && let Some(path) = raw_str
                            .strip_prefix(b"debug information ")
                            .or_else(|| raw_str.strip_prefix(b"image cache "))
                        && sanitizer.would_change_bytes_active(
                            Fields::of(&[FieldClass::ModulePath]),
                            path,
                            &active_rules,
                        )
                    {
                        needs_rewrite = true;
                        break;
                    }
                    if sanitizer.would_change_bytes_active(
                        general_string_fields,
                        raw_str,
                        &active_rules,
                    ) {
                        needs_rewrite = true;
                        break;
                    }
                }
            }
        } else if sec.kind == SectionKind::Dimensions {
            if seen_kinds.contains(&SectionKind::Strings) {
                let reader =
                    SectionReader::open_budgeted(sec.bytes, SectionKind::Dimensions, &budget)?;
                if reader.version != microscope_capture::object::TABLE_VERSION {
                    return Err(ObjectError::UnknownValue {
                        what: "table section version",
                        value: u64::from(reader.version),
                    });
                }
            } else {
                let subset: Vec<RawSection<'_>> = raw_sections
                    .iter()
                    .copied()
                    .filter(|s| matches!(s.kind, SectionKind::Strings | SectionKind::Dimensions))
                    .collect();
                let decoded_dims = decode_tables(&subset)?;
                let mut probe = Tally::default();
                for dim in &decoded_dims.dimensions {
                    let Some(class) = dimension_field_class(&dim.name) else {
                        continue;
                    };
                    let changed = match sanitizer.text(class, &dim.value, &mut probe) {
                        Outcome::Kept => false,
                        Outcome::Replaced(out) => out != dim.value,
                        Outcome::DropField | Outcome::DropRecord => true,
                    };
                    if changed {
                        needs_rewrite = true;
                        break;
                    }
                }
            }
        } else if sec.kind == SectionKind::SyscallBlobs {
            let reader =
                SectionReader::open_budgeted(sec.bytes, SectionKind::SyscallBlobs, &budget)?;
            'blob_pages: for page_idx in 0..reader.page_count() {
                let page = reader.read_page(page_idx)?;
                let before = budget.remaining();
                for (gi, entry) in page.groups.iter().enumerate() {
                    let g =
                        u16::try_from(gi).map_err(|_| ObjectError::Limit("blob group overflow"))?;
                    let m = entry.rows.get() as usize;
                    let (lengths_col_id, data_col_id, blob_fields) =
                        if entry.argument == NOTE_BLOBS_ARGUMENT {
                            (0, 1, Fields::of(&[FieldClass::SyscallPayload]))
                        } else {
                            let class = capture_field_class(
                                entry.abi,
                                u32::from(entry.number.get()),
                                entry.argument,
                            );
                            (2, 3, Fields::of(&[class]))
                        };
                    let lengths = page
                        .column(g, lengths_col_id)?
                        .decode_u32(m, Some(&budget))?;
                    let data_col = page.column(g, data_col_id)?;
                    let decoded_words;
                    let data: &[u8] = match data_col.coding {
                        microscope_capture::object::Coding::Bytes => data_col.data,
                        microscope_capture::object::Coding::Words
                            if entry.argument != NOTE_BLOBS_ARGUMENT =>
                        {
                            let stride = lengths.first().copied().unwrap_or(0) as usize;
                            if lengths.iter().any(|&l| l as usize != stride) {
                                return Err(ObjectError::Layout(
                                    "word-coded blob group has varying lengths".into(),
                                ));
                            }
                            budget.take(m.saturating_mul(stride))?;
                            decoded_words = microscope_capture::object::codec::decode_words(
                                data_col.data,
                                m,
                                stride,
                            )?;
                            &decoded_words
                        }
                        _ => {
                            return Err(ObjectError::Layout(
                                "unexpected coding for syscall blob bytes".into(),
                            ));
                        }
                    };
                    let active_blob_rules =
                        sanitizer.active_rules_for_concat_blobs(data, blob_fields);
                    if active_blob_rules.is_empty() {
                        let mut total = 0_usize;
                        for len_u32 in lengths {
                            total = total
                                .checked_add(len_u32 as usize)
                                .ok_or(ObjectError::Limit("blob data offset overflow"))?;
                        }
                        if total != data.len() {
                            return Err(if total > data.len() {
                                ObjectError::Truncated
                            } else {
                                ObjectError::Layout("unconsumed syscall blob data".into())
                            });
                        }
                        continue;
                    }
                    let mut off = 0_usize;
                    for len_u32 in lengths {
                        let len = len_u32 as usize;
                        let end = off
                            .checked_add(len)
                            .ok_or(ObjectError::Limit("blob data offset overflow"))?;
                        let slice = data.get(off..end).ok_or(ObjectError::Truncated)?;
                        off = end;
                        if slice.is_empty() {
                            continue;
                        }
                        if sanitizer.would_change_bytes_active(
                            blob_fields,
                            slice,
                            &active_blob_rules,
                        ) {
                            needs_rewrite = true;
                            break 'blob_pages;
                        }
                    }
                    if off != data.len() {
                        return Err(ObjectError::Layout("unconsumed syscall blob data".into()));
                    }
                }
                budget.release(before.saturating_sub(budget.remaining()));
            }
        }
        if needs_rewrite {
            break;
        }
    }

    if !needs_rewrite && let Some(pool) = strings_pool_buf.as_deref() {
        let mut string_ranges: Vec<(usize, usize)> = Vec::new();
        let mut off = 0_usize;
        while off < pool.len() {
            let end = memchr::memchr(0, &pool[off..]).map_or(pool.len(), |r| off + r);
            string_ranges.push((off, end));
            off = end + 1;
        }
        let mut checked_zone = vec![false; string_ranges.len()];
        let mut checked_marker = vec![false; string_ranges.len()];

        'zm: for sec in raw_sections {
            let (col_id, fields, active, checked) = match sec.kind {
                SectionKind::Sites if !zone_active_rules.is_empty() => {
                    (0_u8, zone_fields, &zone_active_rules, &mut checked_zone)
                }
                SectionKind::Zones if !zone_active_rules.is_empty() => {
                    (4_u8, zone_fields, &zone_active_rules, &mut checked_zone)
                }
                SectionKind::Tasks if !zone_active_rules.is_empty() => {
                    (3_u8, zone_fields, &zone_active_rules, &mut checked_zone)
                }
                SectionKind::Markers if !marker_active_rules.is_empty() => (
                    3_u8,
                    marker_fields,
                    &marker_active_rules,
                    &mut checked_marker,
                ),
                _ => continue,
            };
            let reader = SectionReader::open_budgeted(sec.bytes, sec.kind, &budget)?;
            if reader.version != microscope_capture::object::TABLE_VERSION {
                return Err(ObjectError::UnknownValue {
                    what: "table section version",
                    value: u64::from(reader.version),
                });
            }
            for page_idx in 0..reader.page_count() {
                let page = reader.read_page(page_idx)?;
                let n = page.rows as usize;
                let mut cur = page
                    .column(
                        microscope_capture::object::codec::WHOLE_SECTION_GROUP,
                        col_id,
                    )?
                    .cursor(n, true)?;
                let mut buf = [0_u64; 512];
                let mut done = 0_usize;
                while done < n {
                    let step = (n - done).min(buf.len());
                    cur.fill_u64(&mut buf[..step])?;
                    for &code in &buf[..step] {
                        if code == 0 {
                            continue;
                        }
                        let idx = usize::try_from(code - 1)
                            .map_err(|_| ObjectError::Capture("dense string id overflow".into()))?;
                        let Some(&(s, e)) = string_ranges.get(idx) else {
                            return Err(ObjectError::Capture(
                                "dense string id out of bounds".into(),
                            ));
                        };
                        if checked[idx] {
                            continue;
                        }
                        checked[idx] = true;
                        let raw_str = &pool[s..e];
                        if !raw_str.is_empty()
                            && sanitizer.would_change_bytes_active(fields, raw_str, active)
                        {
                            needs_rewrite = true;
                            break 'zm;
                        }
                    }
                    done += step;
                }
                cur.finish()?;
            }
        }
    }

    if !needs_rewrite {
        let verbatim = raw_sections
            .iter()
            .map(|sec| EncodedSection {
                kind: sec.kind,
                rows: sec.rows,
                key: sec.key,
                bytes: sec.bytes.to_vec(),
            })
            .collect();
        return Ok((verbatim, true));
    }

    let decoded = decode_tables(raw_sections)?;
    let time_unit = decoded
        .chunks
        .first()
        .map_or(TimeUnit::Ns, |row| row.time_unit);
    let scrubbed = sanitize_chunk(decoded, time_unit, sanitizer);
    let sections = encode_tables(scrubbed.data(), time_unit, zstd_level, 0)?;
    Ok((sections, false))
}

/// Checks whether `sanitizer` would leave an already-decoded [`Capture`] completely
/// unchanged, avoiding redundant zstd decompression when callers already decoded the
/// capture for routing or validation.
#[expect(
    clippy::too_many_lines,
    reason = "checks every sanitized field class on an in-memory Capture with pool prefiltering"
)]
#[must_use]
pub fn capture_is_clean_for_sanitizer(capture: &Capture, sanitizer: &Sanitizer) -> bool {
    if sanitizer.rules.is_empty() {
        return true;
    }

    let mut probe = Tally::default();
    let check_text = |class: FieldClass, text: &str, probe: &mut Tally| -> bool {
        if text.is_empty() {
            return true;
        }
        match sanitizer.text(class, text, probe) {
            Outcome::Kept => true,
            Outcome::Replaced(out) => out == text,
            Outcome::DropField | Outcome::DropRecord => false,
        }
    };

    // 1. Settings (usually <20 rows; may carry JSON argv arrays or path-prefixed keys).
    for s in &capture.settings {
        let key_str = if s.key == NONE {
            ""
        } else {
            capture.string(s.key)
        };
        if let Some(path) = key_str
            .strip_prefix("debug information ")
            .or_else(|| key_str.strip_prefix("image cache "))
            && !check_text(FieldClass::ModulePath, path, &mut probe)
        {
            return false;
        }
        let val_id = s.value;
        if val_id == NONE {
            continue;
        }
        let val_str = capture.string(val_id);
        if val_str.is_empty() {
            continue;
        }
        let is_args_key = arg_setting_suffix(key_str, "arguments").is_some()
            || arg_setting_suffix(key_str, "argv").is_some()
            || setting_field_class(key_str) == Some(FieldClass::ProcessArgs);
        if is_args_key {
            if let Ok(args) = serde_json::from_str::<Vec<String>>(val_str) {
                let changed = match sanitizer.args(&args, &mut probe) {
                    Outcome::Kept => false,
                    Outcome::Replaced(out) => out != args,
                    Outcome::DropField | Outcome::DropRecord => true,
                };
                if changed {
                    return false;
                }
            } else if !check_text(FieldClass::ProcessArgs, val_str, &mut probe) {
                return false;
            }
        } else if let Some(class) = setting_field_class(key_str)
            && !check_text(class, val_str, &mut probe)
        {
            return false;
        }
    }

    // 2. String-pool-backed tables: prefilter each active field group against `capture.strings`
    // once; skip the entire table walk when no rule can match any byte in the pool.
    let pool = &capture.strings;
    let check_ids = |class: FieldClass,
                     ids: &mut dyn Iterator<Item = u32>,
                     seen: &mut foldhash::HashSet<u32>|
     -> bool {
        let fields = Fields::of(&[class]);
        let active = sanitizer.active_rules_for_pool_fields(pool, fields);
        if active.is_empty() {
            return true;
        }
        seen.clear();
        for id in ids {
            if id == NONE || !seen.insert(id) {
                continue;
            }
            let text = capture.string(id);
            if !text.is_empty()
                && sanitizer.would_change_bytes_active(fields, text.as_bytes(), &active)
            {
                return false;
            }
        }
        true
    };

    let mut seen_ids: foldhash::HashSet<u32> = foldhash::HashSet::default();
    if !capture.modules.is_empty()
        && !check_ids(
            FieldClass::ModulePath,
            &mut capture.modules.path.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.processes.is_empty()
        && !check_ids(
            FieldClass::ProcessName,
            &mut capture.processes.name.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.threads.is_empty()
        && !check_ids(
            FieldClass::ThreadName,
            &mut capture.threads.name.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if (!capture.lines.is_empty() || !capture.functions.is_empty() || !capture.sites.is_empty())
        && !check_ids(
            FieldClass::SourcePath,
            &mut capture
                .lines
                .file
                .iter()
                .copied()
                .chain(capture.functions.file.iter().copied())
                .chain(capture.sites.file.iter().copied()),
            &mut seen_ids,
        )
    {
        return false;
    }
    if (!capture.sites.is_empty() || !capture.zones.is_empty() || !capture.tasks.is_empty())
        && !check_ids(
            FieldClass::ZoneText,
            &mut capture
                .sites
                .name
                .iter()
                .copied()
                .chain(capture.zones.value.iter().copied())
                .chain(capture.tasks.labels.iter().copied()),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.markers.is_empty()
        && !check_ids(
            FieldClass::MarkerText,
            &mut capture.markers.text.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.syscall_notes.is_empty()
        && !check_ids(
            FieldClass::SyscallPath,
            &mut capture.syscall_notes.text.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }

    // 3. Syscall capture blobs and note blobs: prefilter the whole `syscall_blobs` buffer once.
    if !capture.syscall_blobs.is_empty() {
        let all_blob_fields = Fields::of(&[
            FieldClass::SyscallPath,
            FieldClass::SyscallString,
            FieldClass::SyscallPayload,
        ]);
        let any_blob_rules =
            sanitizer.active_rules_for_concat_blobs(&capture.syscall_blobs, all_blob_fields);
        if !any_blob_rules.is_empty() {
            for call in &capture.syscalls {
                let raw = capture.blob(call.captures, call.captures_len);
                if raw.is_empty() {
                    continue;
                }
                for item in captures_iter(raw) {
                    let Some(cap) = item else {
                        return false;
                    };
                    if cap.bytes.is_empty() {
                        continue;
                    }
                    let class = capture_field_class(call.abi, call.number, cap.arg);
                    let fields = Fields::of(&[class]);
                    if sanitizer.would_change_bytes_active(fields, cap.bytes, &any_blob_rules) {
                        return false;
                    }
                }
            }
            let payload_fields = Fields::of(&[FieldClass::SyscallPayload]);
            for note in &capture.syscall_notes {
                let raw = capture.blob(note.blob, note.blob_len);
                if !raw.is_empty()
                    && sanitizer.would_change_bytes_active(payload_fields, raw, &any_blob_rules)
                {
                    return false;
                }
            }
        }
    }

    true
}

pub fn decode_post_metadata(
    raw_sections: &[RawSection<'_>],
) -> Result<(Vec<microscope_capture::object::ChunkRow>, Vec<DimensionRow>), ObjectError> {
    let subset: Vec<RawSection<'_>> = raw_sections
        .iter()
        .copied()
        .filter(|sec| {
            matches!(
                sec.kind,
                SectionKind::Strings | SectionKind::Chunk | SectionKind::Dimensions
            )
        })
        .collect();
    let decoded = decode_tables(&subset)?;
    Ok((decoded.chunks, decoded.dimensions))
}
