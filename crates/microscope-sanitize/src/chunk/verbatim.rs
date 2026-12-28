//! Verbatim section re-sanitization, cleanliness checks, and POST metadata decoding.

use std::collections::BTreeSet;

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

const NOTE_BLOBS_ARGUMENT: u8 = u8::MAX;

struct StringsProbe {
    needs_rewrite: bool,
    pool_buf: Option<Vec<u8>>,
    zone_active_rules: Vec<usize>,
    marker_active_rules: Vec<usize>,
}

fn general_string_fields(seen_kinds: &BTreeSet<SectionKind>) -> Fields {
    let mut classes: Vec<FieldClass> = Vec::with_capacity(8);
    if seen_kinds.contains(&SectionKind::Settings) || seen_kinds.contains(&SectionKind::Dimensions)
    {
        classes.push(FieldClass::ProcessArgs);
    }
    if seen_kinds.contains(&SectionKind::Modules)
        || seen_kinds.contains(&SectionKind::Settings)
        || seen_kinds.contains(&SectionKind::Dimensions)
    {
        classes.push(FieldClass::ModulePath);
    }
    if seen_kinds.contains(&SectionKind::Processes) || seen_kinds.contains(&SectionKind::Dimensions)
    {
        classes.push(FieldClass::ProcessName);
    }
    if seen_kinds.contains(&SectionKind::Threads) {
        classes.push(FieldClass::ThreadName);
    }
    if seen_kinds.contains(&SectionKind::Lines)
        || seen_kinds.contains(&SectionKind::Functions)
        || seen_kinds.contains(&SectionKind::Sites)
    {
        classes.push(FieldClass::SourcePath);
    }
    if seen_kinds.contains(&SectionKind::SyscallNotes) {
        classes.push(FieldClass::SyscallPath);
    }
    if seen_kinds.contains(&SectionKind::Dimensions) {
        classes.push(FieldClass::SyscallString);
    }
    Fields::of(&classes)
}

fn pool_string_needs_rewrite(
    raw_str: &[u8],
    has_settings: bool,
    has_json_array: bool,
    general_fields: Fields,
    active_rules: &[usize],
    sanitizer: &Sanitizer,
    probe: &mut Tally,
) -> bool {
    if has_json_array {
        let trimmed = raw_str
            .iter()
            .position(|&b| !b.is_ascii_whitespace())
            .map_or(&[][..], |idx| &raw_str[idx..]);
        if trimmed.starts_with(b"[")
            && (trimmed.starts_with(b"[\"")
                || trimmed
                    .get(1..)
                    .is_some_and(|t| t.iter().find(|&&b| !b.is_ascii_whitespace()) == Some(&b'"')))
            && let Ok(text) = std::str::from_utf8(raw_str)
            && let Ok(args) = serde_json::from_str::<Vec<String>>(text)
        {
            let changed = match sanitizer.args(&args, probe) {
                Outcome::Kept => false,
                Outcome::Replaced(out) => out != args,
                Outcome::DropField | Outcome::DropRecord => true,
            };
            if changed {
                return true;
            }
        }
    }
    if active_rules.is_empty() {
        return false;
    }
    if has_settings
        && let Some(path) = raw_str
            .strip_prefix(b"debug information ")
            .or_else(|| raw_str.strip_prefix(b"image cache "))
        && sanitizer.would_change_bytes_active(
            Fields::of(&[FieldClass::ModulePath]),
            path,
            active_rules,
        )
    {
        return true;
    }
    sanitizer.would_change_bytes_active(general_fields, raw_str, active_rules)
}

fn probe_strings_section(
    sec: &RawSection<'_>,
    seen_kinds: &BTreeSet<SectionKind>,
    general_fields: Fields,
    sanitizer: &Sanitizer,
    budget: &DecodeBudget,
) -> Result<StringsProbe, ObjectError> {
    let reader = SectionReader::open_budgeted(sec.bytes, SectionKind::Strings, budget)?;
    if reader.version != microscope_capture::object::TABLE_VERSION {
        return Err(ObjectError::UnknownValue {
            what: "table section version",
            value: u64::from(reader.version),
        });
    }
    if reader.page_count() != 1 {
        return Ok(StringsProbe {
            needs_rewrite: true,
            pool_buf: None,
            zone_active_rules: Vec::new(),
            marker_active_rules: Vec::new(),
        });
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

    let has_settings = seen_kinds.contains(&SectionKind::Settings);
    let has_zone_sections = seen_kinds.contains(&SectionKind::Zones)
        || seen_kinds.contains(&SectionKind::Sites)
        || seen_kinds.contains(&SectionKind::Tasks);
    let has_marker_sections = seen_kinds.contains(&SectionKind::Markers);

    let active_rules = sanitizer.active_rules_for_pool_fields(pool, general_fields);
    let zone_active_rules = if has_zone_sections {
        sanitizer.active_rules_for_pool_fields(pool, Fields::of(&[FieldClass::ZoneText]))
    } else {
        Vec::new()
    };
    let marker_active_rules = if has_marker_sections {
        sanitizer.active_rules_for_pool_fields(pool, Fields::of(&[FieldClass::MarkerText]))
    } else {
        Vec::new()
    };
    let pool_buf =
        (!zone_active_rules.is_empty() || !marker_active_rules.is_empty()).then(|| pool.to_vec());

    let has_json_array = has_settings && memchr::memchr(b'[', pool).is_some();
    let mut needs_rewrite = false;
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
            if pool_string_needs_rewrite(
                raw_str,
                has_settings,
                has_json_array,
                general_fields,
                &active_rules,
                sanitizer,
                &mut probe,
            ) {
                needs_rewrite = true;
                break;
            }
        }
    }

    Ok(StringsProbe {
        needs_rewrite,
        pool_buf,
        zone_active_rules,
        marker_active_rules,
    })
}

fn probe_dimensions_section(
    sec: &RawSection<'_>,
    raw_sections: &[RawSection<'_>],
    has_strings: bool,
    sanitizer: &Sanitizer,
    budget: &DecodeBudget,
) -> Result<bool, ObjectError> {
    if has_strings {
        let reader = SectionReader::open_budgeted(sec.bytes, SectionKind::Dimensions, budget)?;
        if reader.version != microscope_capture::object::TABLE_VERSION {
            return Err(ObjectError::UnknownValue {
                what: "table section version",
                value: u64::from(reader.version),
            });
        }
        return Ok(false);
    }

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
            return Ok(true);
        }
    }
    Ok(false)
}

fn probe_syscall_blob_group(
    page: &microscope_capture::object::codec::PageReader<'_>,
    gi: usize,
    sanitizer: &Sanitizer,
    budget: &DecodeBudget,
) -> Result<bool, ObjectError> {
    let entry = &page.groups[gi];
    let g = u16::try_from(gi).map_err(|_| ObjectError::Limit("blob group overflow"))?;
    let m = entry.rows.get() as usize;
    let (lengths_col_id, data_col_id, blob_fields) = if entry.argument == NOTE_BLOBS_ARGUMENT {
        (0, 1, Fields::of(&[FieldClass::SyscallPayload]))
    } else {
        let class = capture_field_class(entry.abi, u32::from(entry.number.get()), entry.argument);
        (2, 3, Fields::of(&[class]))
    };
    let lengths = page
        .column(g, lengths_col_id)?
        .decode_u32(m, Some(budget))?;
    let data_col = page.column(g, data_col_id)?;
    let decoded_words;
    let data: &[u8] = match data_col.coding {
        microscope_capture::object::Coding::Bytes => data_col.data,
        microscope_capture::object::Coding::Words if entry.argument != NOTE_BLOBS_ARGUMENT => {
            let stride = lengths.first().copied().unwrap_or(0) as usize;
            if lengths.iter().any(|&l| l as usize != stride) {
                return Err(ObjectError::Layout(
                    "word-coded blob group has varying lengths".into(),
                ));
            }
            budget.take(m.saturating_mul(stride))?;
            decoded_words =
                microscope_capture::object::codec::decode_words(data_col.data, m, stride)?;
            &decoded_words
        }
        _ => {
            return Err(ObjectError::Layout(
                "unexpected coding for syscall blob bytes".into(),
            ));
        }
    };
    let active_blob_rules = sanitizer.active_rules_for_concat_blobs(data, blob_fields);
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
        return Ok(false);
    }
    let mut off = 0_usize;
    for len_u32 in lengths {
        let len = len_u32 as usize;
        let end = off
            .checked_add(len)
            .ok_or(ObjectError::Limit("blob data offset overflow"))?;
        let slice = data.get(off..end).ok_or(ObjectError::Truncated)?;
        off = end;
        if !slice.is_empty()
            && sanitizer.would_change_bytes_active(blob_fields, slice, &active_blob_rules)
        {
            return Ok(true);
        }
    }
    if off != data.len() {
        return Err(ObjectError::Layout("unconsumed syscall blob data".into()));
    }
    Ok(false)
}

fn probe_syscall_blobs_section(
    sec: &RawSection<'_>,
    sanitizer: &Sanitizer,
    budget: &DecodeBudget,
) -> Result<bool, ObjectError> {
    let reader = SectionReader::open_budgeted(sec.bytes, SectionKind::SyscallBlobs, budget)?;
    for page_idx in 0..reader.page_count() {
        let page = reader.read_page(page_idx)?;
        let before = budget.remaining();
        for gi in 0..page.groups.len() {
            if probe_syscall_blob_group(&page, gi, sanitizer, budget)? {
                return Ok(true);
            }
        }
        budget.release(before.saturating_sub(budget.remaining()));
    }
    Ok(false)
}

fn probe_zone_and_marker_sections(
    raw_sections: &[RawSection<'_>],
    pool: &[u8],
    zone_active_rules: &[usize],
    marker_active_rules: &[usize],
    sanitizer: &Sanitizer,
    budget: &DecodeBudget,
) -> Result<bool, ObjectError> {
    let zone_fields = Fields::of(&[FieldClass::ZoneText]);
    let marker_fields = Fields::of(&[FieldClass::MarkerText]);

    let mut string_ranges: Vec<(usize, usize)> = Vec::new();
    let mut off = 0_usize;
    while off < pool.len() {
        let end = memchr::memchr(0, &pool[off..]).map_or(pool.len(), |r| off + r);
        string_ranges.push((off, end));
        off = end + 1;
    }
    let mut checked_zone = vec![false; string_ranges.len()];
    let mut checked_marker = vec![false; string_ranges.len()];

    for sec in raw_sections {
        let (col_id, fields, active, checked) = match sec.kind {
            SectionKind::Sites if !zone_active_rules.is_empty() => {
                (0_u8, zone_fields, zone_active_rules, &mut checked_zone)
            }
            SectionKind::Zones if !zone_active_rules.is_empty() => {
                (4_u8, zone_fields, zone_active_rules, &mut checked_zone)
            }
            SectionKind::Tasks if !zone_active_rules.is_empty() => {
                (3_u8, zone_fields, zone_active_rules, &mut checked_zone)
            }
            SectionKind::Markers if !marker_active_rules.is_empty() => (
                3_u8,
                marker_fields,
                marker_active_rules,
                &mut checked_marker,
            ),
            _ => continue,
        };
        let reader = SectionReader::open_budgeted(sec.bytes, sec.kind, budget)?;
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
                        return Err(ObjectError::Capture("dense string id out of bounds".into()));
                    };
                    if checked[idx] {
                        continue;
                    }
                    checked[idx] = true;
                    let raw_str = &pool[s..e];
                    if !raw_str.is_empty()
                        && sanitizer.would_change_bytes_active(fields, raw_str, active)
                    {
                        return Ok(true);
                    }
                }
                done += step;
            }
            cur.finish()?;
        }
    }
    Ok(false)
}

/// Re-sanitizes encoded sections under `sanitizer`, returning `(sections, true)`
/// verbatim when no rule would change any byte.
///
/// Probes `Strings`, `Dimensions`, and `SyscallBlobs` first to avoid full
/// table decode and re-encode on already-clean posts.
pub fn re_sanitize_sections_verbatim(
    raw_sections: &[RawSection<'_>],
    sanitizer: &Sanitizer,
    zstd_level: i32,
) -> Result<(Vec<EncodedSection>, bool), ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    let mut seen_kinds = BTreeSet::new();
    for sec in raw_sections {
        if !seen_kinds.insert(sec.kind) {
            return Err(ObjectError::Layout(format!(
                "duplicate section kind {:?}",
                sec.kind
            )));
        }
    }

    let general_fields = general_string_fields(&seen_kinds);
    let mut needs_rewrite = false;
    let mut strings_pool_buf: Option<Vec<u8>> = None;
    let mut zone_active_rules: Vec<usize> = Vec::new();
    let mut marker_active_rules: Vec<usize> = Vec::new();

    for sec in raw_sections {
        match sec.kind {
            SectionKind::Strings => {
                let probed =
                    probe_strings_section(sec, &seen_kinds, general_fields, sanitizer, &budget)?;
                needs_rewrite = probed.needs_rewrite;
                strings_pool_buf = probed.pool_buf;
                zone_active_rules = probed.zone_active_rules;
                marker_active_rules = probed.marker_active_rules;
            }
            SectionKind::Dimensions => {
                needs_rewrite = probe_dimensions_section(
                    sec,
                    raw_sections,
                    seen_kinds.contains(&SectionKind::Strings),
                    sanitizer,
                    &budget,
                )?;
            }
            SectionKind::SyscallBlobs => {
                needs_rewrite = probe_syscall_blobs_section(sec, sanitizer, &budget)?;
            }
            _ => {}
        }
        if needs_rewrite {
            break;
        }
    }

    if !needs_rewrite && let Some(pool) = strings_pool_buf.as_deref() {
        needs_rewrite = probe_zone_and_marker_sections(
            raw_sections,
            pool,
            &zone_active_rules,
            &marker_active_rules,
            sanitizer,
            &budget,
        )?;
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

fn settings_are_clean(capture: &Capture, sanitizer: &Sanitizer) -> bool {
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
    true
}

fn string_ids_are_clean(
    capture: &Capture,
    sanitizer: &Sanitizer,
    class: FieldClass,
    ids: impl Iterator<Item = u32>,
    seen: &mut foldhash::HashSet<u32>,
) -> bool {
    let fields = Fields::of(&[class]);
    let active = sanitizer.active_rules_for_pool_fields(&capture.strings, fields);
    if active.is_empty() {
        return true;
    }
    seen.clear();
    for id in ids {
        if id == NONE || !seen.insert(id) {
            continue;
        }
        let text = capture.string(id);
        if !text.is_empty() && sanitizer.would_change_bytes_active(fields, text.as_bytes(), &active)
        {
            return false;
        }
    }
    true
}

fn string_tables_are_clean(capture: &Capture, sanitizer: &Sanitizer) -> bool {
    let mut seen_ids: foldhash::HashSet<u32> = foldhash::HashSet::default();
    if !capture.modules.is_empty()
        && !string_ids_are_clean(
            capture,
            sanitizer,
            FieldClass::ModulePath,
            capture.modules.path.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.processes.is_empty()
        && !string_ids_are_clean(
            capture,
            sanitizer,
            FieldClass::ProcessName,
            capture.processes.name.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.threads.is_empty()
        && !string_ids_are_clean(
            capture,
            sanitizer,
            FieldClass::ThreadName,
            capture.threads.name.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if (!capture.lines.is_empty() || !capture.functions.is_empty() || !capture.sites.is_empty())
        && !string_ids_are_clean(
            capture,
            sanitizer,
            FieldClass::SourcePath,
            capture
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
        && !string_ids_are_clean(
            capture,
            sanitizer,
            FieldClass::ZoneText,
            capture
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
        && !string_ids_are_clean(
            capture,
            sanitizer,
            FieldClass::MarkerText,
            capture.markers.text.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.syscall_notes.is_empty()
        && !string_ids_are_clean(
            capture,
            sanitizer,
            FieldClass::SyscallPath,
            capture.syscall_notes.text.iter().copied(),
            &mut seen_ids,
        )
    {
        return false;
    }
    true
}

fn syscall_blobs_are_clean(capture: &Capture, sanitizer: &Sanitizer) -> bool {
    if capture.syscall_blobs.is_empty() {
        return true;
    }
    let all_blob_fields = Fields::of(&[
        FieldClass::SyscallPath,
        FieldClass::SyscallString,
        FieldClass::SyscallPayload,
    ]);
    let any_blob_rules =
        sanitizer.active_rules_for_concat_blobs(&capture.syscall_blobs, all_blob_fields);
    if any_blob_rules.is_empty() {
        return true;
    }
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
    true
}

/// Checks whether `sanitizer` would leave an already-decoded [`Capture`] completely
/// unchanged, avoiding redundant zstd decompression when callers already decoded the
/// capture for routing or validation.
#[must_use]
pub fn capture_is_clean_for_sanitizer(capture: &Capture, sanitizer: &Sanitizer) -> bool {
    if sanitizer.rules.is_empty() {
        return true;
    }
    settings_are_clean(capture, sanitizer)
        && string_tables_are_clean(capture, sanitizer)
        && syscall_blobs_are_clean(capture, sanitizer)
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
