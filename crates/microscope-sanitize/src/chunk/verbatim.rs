//! Cleanliness checks for decoded captures and POST metadata decoding.

use microscope_capture::capture::Capture;
use microscope_capture::capture::records::{NONE, captures_iter};
use microscope_capture::object::{
    DimensionRow, ObjectError, RawSection, SectionKind, decode_tables,
};

use super::super::{FieldClass, Fields, Outcome, Sanitizer, Tally};
use super::{arg_setting_suffix, capture_field_class, setting_field_class};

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
