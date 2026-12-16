use std::borrow::Cow;
use std::collections::BTreeMap;

use foldhash::HashMap;

use microscope_capture::capture::Capture;
use microscope_capture::capture::records::{FrameKind, NONE, captures_iter};
use microscope_capture::object::{
    ChunkData, DEFAULT_ZSTD_LEVEL, DecodeBudget, DimensionRow, EncodedSection,
    MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, ObjectKind, ObjectLevel, ObjectWriter, PartKind,
    PartSpec, RawSection, SanitizerCountRow, SectionKind, SectionReader, Signal, TimeUnit,
    decode_tables, encode_tables, merge_chunks, round_capture_times,
};
use microscope_primitives::strings::{StrId, Strings, StringsBuilder};
use microscope_syscalls::{Abi, CaptureState, ReadAt, SyscallId, specs};

use super::{FieldClass, Outcome, Sanitizer, Tally};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizedCapture {
    pub capture: Capture,
    pub counts: Vec<SanitizerCountRow>,
}

impl SanitizedCapture {
    #[must_use]
    pub fn total_fired(&self) -> u64 {
        self.counts.iter().map(|row| row.fired).sum()
    }
}

#[must_use]
pub fn sanitize_capture(capture: Capture, sanitizer: &Sanitizer) -> SanitizedCapture {
    let raw = ChunkData {
        capture,
        chunks: Vec::new(),
        dimensions: Vec::new(),
        sanitizer_counts: Vec::new(),
    };
    let data = sanitize_chunk(raw, TimeUnit::Ns, sanitizer).into_data();
    SanitizedCapture {
        capture: data.capture,
        counts: data.sanitizer_counts,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizedChunk {
    data: ChunkData,
    time_unit: TimeUnit,
}

impl SanitizedChunk {
    #[must_use]
    pub const fn data(&self) -> &ChunkData {
        &self.data
    }

    #[must_use]
    pub const fn time_unit(&self) -> TimeUnit {
        self.time_unit
    }

    #[must_use]
    pub fn into_data(self) -> ChunkData {
        self.data
    }

    #[must_use]
    pub fn re_sanitize(self, sanitizer: &Sanitizer) -> Self {
        sanitize_chunk(self.data, self.time_unit, sanitizer)
    }

    pub fn encode_single(&self, writer: u64, created_at: i64) -> Result<Vec<u8>, ObjectError> {
        encode_post(
            std::slice::from_ref(self),
            writer,
            created_at,
            DEFAULT_ZSTD_LEVEL,
        )
        .map(EncodedPost::into_bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPost {
    bytes: Vec<u8>,
    first_chunk: u64,
    last_chunk: u64,
}

impl EncodedPost {
    /// Wraps an already-encoded `USCOPEOB v2` post (such as a multi-signal telemetry post).
    #[must_use]
    pub const fn from_raw(bytes: Vec<u8>, first_chunk: u64, last_chunk: u64) -> Self {
        Self {
            bytes,
            first_chunk,
            last_chunk,
        }
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    #[must_use]
    pub const fn first_chunk(&self) -> u64 {
        self.first_chunk
    }

    #[must_use]
    pub const fn last_chunk(&self) -> u64 {
        self.last_chunk
    }
}

pub fn encode_post(
    chunks: &[SanitizedChunk],
    writer: u64,
    created_at: i64,
    zstd_level: i32,
) -> Result<EncodedPost, ObjectError> {
    if chunks.is_empty() {
        return Err(ObjectError::Layout("cannot encode an empty post".into()));
    }

    let merged_owned: Option<ChunkData>;
    let merged: &ChunkData = if chunks.len() == 1 {
        &chunks[0].data
    } else {
        let raw_chunks: Vec<ChunkData> = chunks.iter().map(|c| c.data.clone()).collect();
        merged_owned = Some(merge_chunks(&raw_chunks)?);
        merged_owned
            .as_ref()
            .ok_or_else(|| ObjectError::Layout("missing chunk".into()))?
    };

    let time_unit = chunks
        .iter()
        .map(|c| c.time_unit)
        .min()
        .unwrap_or(TimeUnit::Ms);
    let (starts_at, ends_at) = merged.time_bounds();
    let first_chunk = merged.chunks.iter().map(|c| c.number).min().unwrap_or(0);
    let last_chunk = merged.chunks.iter().map(|c| c.number).max().unwrap_or(0);

    let sections = encode_tables(merged, time_unit, zstd_level, 0)?;
    microscope_capture::object::verify_chunk_decode_budget(
        merged,
        &sections,
        MAX_DECOMPRESSED_OBJECT_BYTES,
    )?;
    let mut object = ObjectWriter::new(ObjectKind::Post, ObjectLevel::None, created_at, writer);
    object.add_part(&PartSpec {
        org_id: 0,
        project_id: 0,
        starts_at,
        ends_at,
        signal: Signal::Profile,
        part: PartKind::Chunks,
        sections,
    })?;
    let (bytes, _) = object.finish()?;

    Ok(EncodedPost {
        bytes,
        first_chunk,
        last_chunk,
    })
}

const fn abi_of(code: u8) -> Option<Abi> {
    match code {
        0 => Some(Abi::X86_64),
        1 => Some(Abi::X86_32),
        2 => Some(Abi::X32),
        _ => None,
    }
}

fn capture_field_class(abi: u8, number: u32, arg: u8) -> FieldClass {
    let spec_arg = abi_of(abi)
        .and_then(|abi| specs::spec(SyscallId::new(abi, number)))
        .and_then(|spec| spec.args.get(usize::from(arg)).copied());
    match spec_arg {
        Some(specs::Arg::Path) => FieldClass::SyscallPath,
        Some(specs::Arg::Str | specs::Arg::StrArray) => FieldClass::SyscallString,
        _ => FieldClass::SyscallPayload,
    }
}

fn setting_field_class(key: &str) -> Option<FieldClass> {
    if matches!(key, "arguments" | "command" | "argv")
        || key.starts_with("arguments ")
        || key.starts_with("command ")
    {
        return Some(FieldClass::ProcessArgs);
    }
    if key.starts_with("debug information ") || key.starts_with("image cache ") {
        return Some(FieldClass::ModulePath);
    }
    match key {
        "program" | "executable" => Some(FieldClass::ModulePath),
        _ => None,
    }
}

fn sanitize_setting_key(
    strings: &mut StringsBuilder,
    key_str: &str,
    sanitizer: &Sanitizer,
    tally: &mut Tally,
) -> Option<u32> {
    for prefix in ["debug information ", "image cache "] {
        if let Some(path) = key_str.strip_prefix(prefix) {
            return match sanitizer.text(FieldClass::ModulePath, path, tally) {
                Outcome::Kept => Some(strings.push(key_str).map_or(NONE, |StrId(i)| i)),
                Outcome::Replaced(changed) => {
                    let rewritten =
                        format!("{prefix}{}", changed.split('\0').next().unwrap_or_default());
                    Some(strings.push(&rewritten).map_or(NONE, |StrId(i)| i))
                }
                Outcome::DropField | Outcome::DropRecord => None,
            };
        }
    }
    Some(strings.push(key_str).map_or(NONE, |StrId(i)| i))
}

fn dimension_field_class(name: &str) -> Option<FieldClass> {
    match name {
        "service.name" | "microscope.project" | "process.executable.build_id" => None,
        "process.command_args" | "process.command_line" => Some(FieldClass::ProcessArgs),
        "process.executable.path" => Some(FieldClass::ModulePath),
        "process.executable.name" => Some(FieldClass::ProcessName),
        _ => Some(FieldClass::SyscallString),
    }
}

struct CachedString {
    new_id: u32,
    drop_record: bool,
    fired: Option<Vec<(usize, u64)>>,
}

struct StringSanitizeCache {
    entries: HashMap<(u32, u8), CachedString>,
}

impl StringSanitizeCache {
    fn new() -> Self {
        Self {
            entries: HashMap::default(),
        }
    }

    fn copy(&mut self, old: &Capture, strings: &mut StringsBuilder, id: u32) -> u32 {
        if id == NONE {
            return NONE;
        }
        let key = (id, u8::MAX);
        if let Some(hit) = self.entries.get(&key) {
            return hit.new_id;
        }
        let new_id = strings.push(old.string(id)).map_or(NONE, |StrId(i)| i);
        self.entries.insert(
            key,
            CachedString {
                new_id,
                drop_record: false,
                fired: None,
            },
        );
        new_id
    }

    fn sanitize(
        &mut self,
        old: &Capture,
        strings: &mut StringsBuilder,
        id: u32,
        class: Option<FieldClass>,
        sanitizer: &Sanitizer,
        tally: &mut Tally,
    ) -> (u32, bool) {
        if id == NONE {
            return (NONE, false);
        }
        let Some(class) = class else {
            return (self.copy(old, strings, id), false);
        };
        let key = (id, class as u8);
        if let Some(hit) = self.entries.get(&key) {
            if let Some(fired) = &hit.fired {
                for &(rule_idx, times) in fired {
                    tally.fired(rule_idx, class, times);
                }
            }
            return (hit.new_id, hit.drop_record);
        }

        let text = old.string(id);
        let mut local_tally = Tally::default();
        let (new_id, drop_record) = match sanitizer.text(class, text, &mut local_tally) {
            Outcome::Kept => (strings.push(text).map_or(NONE, |StrId(i)| i), false),
            Outcome::Replaced(changed) => (
                strings
                    .push(changed.split('\0').next().unwrap_or_default())
                    .map_or(NONE, |StrId(i)| i),
                false,
            ),
            Outcome::DropField => (NONE, false),
            Outcome::DropRecord => (NONE, true),
        };
        let fired = if local_tally.by_field.is_empty() {
            None
        } else {
            let mut list = Vec::with_capacity(local_tally.by_field.len());
            for (&(rule_idx, c), &times) in &local_tally.by_field {
                tally.fired(rule_idx, c, times);
                list.push((rule_idx, times));
            }
            Some(list)
        };
        self.entries.insert(
            key,
            CachedString {
                new_id,
                drop_record,
                fired,
            },
        );
        (new_id, drop_record)
    }
}

fn sanitize_string_id(
    old: &Capture,
    strings: &mut StringsBuilder,
    id: u32,
    class: Option<FieldClass>,
    sanitizer: &Sanitizer,
    tally: &mut Tally,
    cache: &mut StringSanitizeCache,
) -> (u32, bool) {
    cache.sanitize(old, strings, id, class, sanitizer, tally)
}

fn arg_setting_suffix(key: &str, prefix: &str) -> Option<String> {
    if key == prefix {
        Some(String::new())
    } else {
        key.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix(' '))
            .map(str::to_owned)
    }
}

fn sanitize_arguments_setting(
    old: &Capture,
    strings: &mut StringsBuilder,
    id: u32,
    sanitizer: &Sanitizer,
    tally: &mut Tally,
) -> (u32, Option<Vec<String>>) {
    if id == NONE {
        return (NONE, None);
    }

    let text = old.string(id);
    if let Ok(args) = serde_json::from_str::<Vec<String>>(text) {
        return match sanitizer.args(&args, tally) {
            Outcome::Kept => (strings.push(text).map_or(NONE, |StrId(i)| i), Some(args)),
            Outcome::Replaced(changed) => {
                let encoded = serde_json::to_string(&changed).unwrap_or_else(|_| "[]".to_owned());
                (
                    strings
                        .push(encoded.split('\0').next().unwrap_or_default())
                        .map_or(NONE, |StrId(i)| i),
                    Some(changed),
                )
            }
            Outcome::DropField | Outcome::DropRecord => (NONE, Some(Vec::new())),
        };
    }

    let out = match sanitizer.text(FieldClass::ProcessArgs, text, tally) {
        Outcome::Kept => strings.push(text).map_or(NONE, |StrId(i)| i),
        Outcome::Replaced(changed) => strings
            .push(changed.split('\0').next().unwrap_or_default())
            .map_or(NONE, |StrId(i)| i),
        Outcome::DropField | Outcome::DropRecord => NONE,
    };
    (out, None)
}

/// Sanitizes a capture chunk and rebuilds its string and blob pools.
///
/// Rounds timestamps to `time_unit` and remaps `SyscallNote::calls` indices
/// whenever syscalls are dropped.
#[expect(
    clippy::too_many_lines,
    reason = "classifies and sanitizes every string and payload field across all capture tables"
)]
#[must_use]
pub fn sanitize_chunk(
    mut raw: ChunkData,
    time_unit: TimeUnit,
    sanitizer: &Sanitizer,
) -> SanitizedChunk {
    round_capture_times(&mut raw.capture, time_unit);

    let old = raw.capture;
    let mut strings = StringsBuilder::default();
    let mut tally = Tally::default();
    let mut str_cache = StringSanitizeCache::new();

    let mut sanitized_args_by_scope: BTreeMap<String, (u32, Vec<String>)> = BTreeMap::new();
    for s in &old.settings {
        let key_str = old.string(s.key.get());
        if let Some(scope) =
            arg_setting_suffix(key_str, "arguments").or_else(|| arg_setting_suffix(key_str, "argv"))
        {
            let (new_val, parsed) = sanitize_arguments_setting(
                &old,
                &mut strings,
                s.value.get(),
                sanitizer,
                &mut tally,
            );
            if let Some(args) = parsed {
                sanitized_args_by_scope.insert(scope, (new_val, args));
            }
        }
    }

    let settings = old
        .settings
        .iter()
        .filter_map(|s| {
            let key_str = old.string(s.key.get());
            let key = if s.key.get() == NONE {
                NONE
            } else {
                sanitize_setting_key(&mut strings, key_str, sanitizer, &mut tally)?
            };
            let value = if let Some(scope) = arg_setting_suffix(key_str, "arguments")
                .or_else(|| arg_setting_suffix(key_str, "argv"))
                && let Some(&(cached, _)) = sanitized_args_by_scope.get(&scope)
            {
                cached
            } else if let Some(scope) = arg_setting_suffix(key_str, "command")
                && let Some((_, clean_args)) = sanitized_args_by_scope.get(&scope)
            {
                if clean_args.is_empty() {
                    NONE
                } else {
                    let joined = clean_args.join(" ");
                    let final_text =
                        match sanitizer.text(FieldClass::ProcessArgs, &joined, &mut tally) {
                            Outcome::Kept => Some(joined),
                            Outcome::Replaced(changed) => Some(changed),
                            Outcome::DropField | Outcome::DropRecord => None,
                        };
                    final_text.map_or(NONE, |t| {
                        strings
                            .push(t.split('\0').next().unwrap_or_default())
                            .map_or(NONE, |StrId(i)| i)
                    })
                }
            } else {
                match setting_field_class(key_str) {
                    Some(FieldClass::ProcessArgs) => {
                        sanitize_arguments_setting(
                            &old,
                            &mut strings,
                            s.value.get(),
                            sanitizer,
                            &mut tally,
                        )
                        .0
                    }
                    class => {
                        let (val, drop_record) = sanitize_string_id(
                            &old,
                            &mut strings,
                            s.value.get(),
                            class,
                            sanitizer,
                            &mut tally,
                            &mut str_cache,
                        );
                        if drop_record {
                            return None;
                        }
                        val
                    }
                }
            };
            Some(microscope_capture::capture::records::Setting {
                key: key.into(),
                value: value.into(),
            })
        })
        .collect();

    let modules = old
        .modules
        .iter()
        .map(|m| {
            let path = sanitize_string_id(
                &old,
                &mut strings,
                m.path.get(),
                Some(FieldClass::ModulePath),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            let build_id = str_cache.copy(&old, &mut strings, m.build_id.get());
            microscope_capture::capture::records::Module {
                path: path.into(),
                build_id: build_id.into(),
                ..*m
            }
        })
        .collect();

    let processes = old
        .processes
        .iter()
        .map(|p| {
            let name = sanitize_string_id(
                &old,
                &mut strings,
                p.name.get(),
                Some(FieldClass::ProcessName),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            microscope_capture::capture::records::Process {
                name: name.into(),
                ..*p
            }
        })
        .collect();

    let threads = old
        .threads
        .iter()
        .map(|t| {
            let name = sanitize_string_id(
                &old,
                &mut strings,
                t.name.get(),
                Some(FieldClass::ThreadName),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            microscope_capture::capture::records::Thread {
                name: name.into(),
                ..*t
            }
        })
        .collect();

    let frames = old
        .frames
        .iter()
        .map(|f| {
            let address = match FrameKind::from_number(f.kind) {
                Some(kind) if kind.named() => {
                    let old_id = u32::try_from(f.address.get()).unwrap_or(NONE);
                    u64::from(str_cache.copy(&old, &mut strings, old_id))
                }
                _ => f.address.get(),
            };
            microscope_capture::capture::records::Frame {
                address: address.into(),
                ..*f
            }
        })
        .collect();

    let lines = old
        .lines
        .iter()
        .map(|l| {
            let file = sanitize_string_id(
                &old,
                &mut strings,
                l.file.get(),
                Some(FieldClass::SourcePath),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            microscope_capture::capture::records::Line {
                file: file.into(),
                ..*l
            }
        })
        .collect();

    let functions = old
        .functions
        .iter()
        .map(|f| {
            let name = str_cache.copy(&old, &mut strings, f.name.get());
            let file = sanitize_string_id(
                &old,
                &mut strings,
                f.file.get(),
                Some(FieldClass::SourcePath),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            microscope_capture::capture::records::Function {
                name: name.into(),
                file: file.into(),
                ..*f
            }
        })
        .collect();

    let sites = old
        .sites
        .iter()
        .map(|s| {
            let name = sanitize_string_id(
                &old,
                &mut strings,
                s.name.get(),
                Some(FieldClass::ZoneText),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            let file = sanitize_string_id(
                &old,
                &mut strings,
                s.file.get(),
                Some(FieldClass::SourcePath),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            microscope_capture::capture::records::Site {
                name: name.into(),
                file: file.into(),
                ..*s
            }
        })
        .collect();

    let mut zones = Vec::with_capacity(old.zones.len());
    let mut zone_ranges = Vec::with_capacity(old.zone_ranges.len());
    for range in &old.zone_ranges {
        let start = u32::try_from(zones.len()).unwrap_or(u32::MAX);
        for zone in old.range_zones(range) {
            let (value, drop_record) = sanitize_string_id(
                &old,
                &mut strings,
                zone.value.get(),
                Some(FieldClass::ZoneText),
                sanitizer,
                &mut tally,
                &mut str_cache,
            );
            if !drop_record {
                zones.push(microscope_capture::capture::records::Zone {
                    value: value.into(),
                    ..*zone
                });
            }
        }
        let count = u32::try_from(zones.len())
            .unwrap_or(u32::MAX)
            .saturating_sub(start);
        if count > 0 {
            zone_ranges.push(microscope_capture::capture::records::ZoneRange {
                thread: range.thread,
                depth: range.depth,
                start: start.into(),
                count: count.into(),
            });
        }
    }

    let markers = old
        .markers
        .iter()
        .filter_map(|m| {
            let (text, drop_record) = sanitize_string_id(
                &old,
                &mut strings,
                m.text.get(),
                Some(FieldClass::MarkerText),
                sanitizer,
                &mut tally,
                &mut str_cache,
            );
            (!drop_record).then_some(microscope_capture::capture::records::Marker {
                text: text.into(),
                ..*m
            })
        })
        .collect();

    let tasks = old
        .tasks
        .iter()
        .map(|t| {
            let runtime = str_cache.copy(&old, &mut strings, t.runtime.get());
            let labels = sanitize_string_id(
                &old,
                &mut strings,
                t.labels.get(),
                Some(FieldClass::ZoneText),
                sanitizer,
                &mut tally,
                &mut str_cache,
            )
            .0;
            microscope_capture::capture::records::Task {
                runtime: runtime.into(),
                labels: labels.into(),
                ..*t
            }
        })
        .collect();

    let task_waits = old
        .task_waits
        .iter()
        .map(|w| {
            let state = str_cache.copy(&old, &mut strings, w.state.get());
            microscope_capture::capture::records::TaskWait {
                state: state.into(),
                ..*w
            }
        })
        .collect();

    let blob_fields = super::Fields::of(&[
        FieldClass::SyscallPayload,
        FieldClass::SyscallPath,
        FieldClass::SyscallString,
    ]);
    let active_blob_rules = if old.syscall_blobs.is_empty() {
        Vec::new()
    } else {
        sanitizer.active_rules_for_concat_blobs(&old.syscall_blobs, blob_fields)
    };

    let mut syscalls = Vec::with_capacity(old.syscalls.len());
    let mut syscall_blobs = Vec::with_capacity(old.syscall_blobs.len());
    let mut kept_before = Vec::with_capacity(old.syscalls.len() + 1);
    kept_before.push(0_u32);

    for call in &old.syscalls {
        let bytes = old.blob(call.captures.get(), call.captures_len.get());
        if bytes.is_empty() {
            syscalls.push(microscope_capture::capture::records::Syscall {
                captures: NONE.into(),
                captures_len: 0.into(),
                ..*call
            });
            kept_before.push(u32::try_from(syscalls.len()).unwrap_or(u32::MAX));
            continue;
        }

        let mut malformed = false;
        let mut drop_call = false;
        let mut any_changed = false;
        let mut rebuilt: Vec<u8> = Vec::new();
        let mut seen_bytes = 0_usize;

        for item in captures_iter(bytes) {
            let Some(cap) = item else {
                malformed = true;
                break;
            };
            let cap_wire_len = 12 + cap.bytes.len();
            let sanitized_bytes: Cow<'_, [u8]> =
                if cap.bytes.is_empty() || active_blob_rules.is_empty() {
                    Cow::Borrowed(cap.bytes)
                } else {
                    let class = capture_field_class(call.abi, call.number.get(), cap.arg);
                    match sanitizer.bytes_active(class, cap.bytes, &mut tally, &active_blob_rules) {
                        Outcome::Kept => Cow::Borrowed(cap.bytes),
                        Outcome::Replaced(changed) => {
                            any_changed = true;
                            Cow::Owned(changed)
                        }
                        Outcome::DropField => {
                            any_changed = true;
                            Cow::Borrowed(&[])
                        }
                        Outcome::DropRecord => {
                            drop_call = true;
                            break;
                        }
                    }
                };

            if any_changed {
                if rebuilt.is_empty() && seen_bytes > 0 {
                    rebuilt.reserve(bytes.len());
                    rebuilt.extend_from_slice(&bytes[..seen_bytes]);
                }
                let when = match cap.when {
                    ReadAt::Entry => 0_u8,
                    ReadAt::Exit => 1_u8,
                };
                let (state, wanted) = match cap.state {
                    CaptureState::Complete => (0_u8, 0_u32),
                    CaptureState::Truncated { wanted } => (1_u8, wanted),
                    CaptureState::Unreadable => (2_u8, 0_u32),
                    CaptureState::NotRequested => (3_u8, 0_u32),
                };
                let len = u32::try_from(sanitized_bytes.len()).unwrap_or(u32::MAX);
                rebuilt.extend_from_slice(&[cap.arg, when, state, 0]);
                rebuilt.extend_from_slice(&wanted.to_le_bytes());
                rebuilt.extend_from_slice(&len.to_le_bytes());
                rebuilt.extend_from_slice(&sanitized_bytes);
            }
            seen_bytes += cap_wire_len;
        }

        if malformed {
            syscalls.push(microscope_capture::capture::records::Syscall {
                captures: NONE.into(),
                captures_len: 0.into(),
                ..*call
            });
            kept_before.push(u32::try_from(syscalls.len()).unwrap_or(u32::MAX));
            continue;
        }

        if !drop_call {
            let final_bytes = if any_changed {
                rebuilt.as_slice()
            } else {
                bytes
            };
            let (captures, captures_len) = if final_bytes.is_empty() {
                (NONE, 0)
            } else {
                let start = u32::try_from(syscall_blobs.len()).unwrap_or(u32::MAX);
                let len = u32::try_from(final_bytes.len()).unwrap_or(u32::MAX);
                syscall_blobs.extend_from_slice(final_bytes);
                (start, len)
            };
            syscalls.push(microscope_capture::capture::records::Syscall {
                captures: captures.into(),
                captures_len: captures_len.into(),
                ..*call
            });
        }
        kept_before.push(u32::try_from(syscalls.len()).unwrap_or(u32::MAX));
    }

    let mut syscall_notes = Vec::with_capacity(old.syscall_notes.len());
    for note in &old.syscall_notes {
        let (text, drop_text) = sanitize_string_id(
            &old,
            &mut strings,
            note.text.get(),
            Some(FieldClass::SyscallPath),
            sanitizer,
            &mut tally,
            &mut str_cache,
        );
        if drop_text {
            continue;
        }

        let old_blob = old.blob(note.blob.get(), note.blob_len.get());
        let (blob, blob_len) = if old_blob.is_empty() {
            (NONE, 0)
        } else {
            match sanitizer.bytes(FieldClass::SyscallPayload, old_blob, &mut tally) {
                Outcome::Kept => {
                    let start = u32::try_from(syscall_blobs.len()).unwrap_or(u32::MAX);
                    let len = u32::try_from(old_blob.len()).unwrap_or(u32::MAX);
                    syscall_blobs.extend_from_slice(old_blob);
                    (start, len)
                }
                Outcome::Replaced(changed) => {
                    let start = u32::try_from(syscall_blobs.len()).unwrap_or(u32::MAX);
                    let len = u32::try_from(changed.len()).unwrap_or(u32::MAX);
                    syscall_blobs.extend_from_slice(&changed);
                    (start, len)
                }
                Outcome::DropField => (NONE, 0),
                Outcome::DropRecord => continue,
            }
        };

        let mapped_calls = kept_before
            .get(note.calls.get() as usize)
            .copied()
            .unwrap_or_else(|| u32::try_from(syscalls.len()).unwrap_or(u32::MAX));
        syscall_notes.push(microscope_capture::capture::records::SyscallNote {
            text: text.into(),
            blob: blob.into(),
            blob_len: blob_len.into(),
            calls: mapped_calls.into(),
            ..*note
        });
    }

    let dimensions: Vec<DimensionRow> = raw
        .dimensions
        .into_iter()
        .filter_map(|dim| {
            let Some(class) = dimension_field_class(&dim.name) else {
                return Some(dim);
            };
            match sanitizer.text(class, &dim.value, &mut tally) {
                Outcome::Kept => Some(dim),
                Outcome::Replaced(value) => Some(DimensionRow { value, ..dim }),
                Outcome::DropField => Some(DimensionRow {
                    value: String::new(),
                    ..dim
                }),
                Outcome::DropRecord => None,
            }
        })
        .collect();

    let mut counts_map: BTreeMap<(String, u16), u64> = BTreeMap::new();
    for row in raw.sanitizer_counts {
        *counts_map.entry((row.rule, row.field)).or_default() += row.fired;
    }
    for (rule, class, fired) in sanitizer.fired_by_field(&tally) {
        if fired > 0 {
            *counts_map
                .entry((rule.to_owned(), class.number()))
                .or_default() += fired;
        }
    }
    let sanitizer_counts = counts_map
        .into_iter()
        .map(|((rule, field), fired)| SanitizerCountRow { rule, field, fired })
        .collect();

    let rule_names: String = sanitizer.rules().collect::<Vec<_>>().join(",");
    let chunks = raw
        .chunks
        .into_iter()
        .map(|mut chunk| {
            chunk.time_unit = time_unit;
            if chunk.rules.is_empty() {
                chunk.rules.clone_from(&rule_names);
            }
            chunk
        })
        .collect();

    let capture = Capture {
        strings: strings.into_bytes(),
        settings,
        modules,
        processes,
        threads,
        mappings: old.mappings,
        frames,
        stacks: old.stacks,
        samples: old.samples,
        sample_events: old.sample_events,
        sample_ranges: old.sample_ranges,
        frame_symbols: old.frame_symbols,
        lines,
        functions,
        accounting: old.accounting,
        off_cpu: old.off_cpu,
        off_cpu_ranges: old.off_cpu_ranges,
        sites,
        zones,
        zone_ranges,
        plots: old.plots,
        markers,
        tasks,
        task_waits,
        gaps: old.gaps,
        syscalls,
        syscall_blobs,
        syscall_notes,
        syscall_stats: old.syscall_stats,
        syscall_errnos: old.syscall_errnos,
    };

    if cfg!(debug_assertions)
        && let Err(error) = capture.validate()
    {
        debug_assert!(false, "sanitized capture is invalid: {error}");
    }

    let _ = Strings(&capture.strings);
    SanitizedChunk {
        data: ChunkData {
            capture,
            chunks,
            dimensions,
            sanitizer_counts,
        },
        time_unit,
    }
}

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
    let general_string_fields = super::Fields::of(&general_field_classes);
    let zone_fields = super::Fields::of(&[FieldClass::ZoneText]);
    let marker_fields = super::Fields::of(&[FieldClass::MarkerText]);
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
                            super::Fields::of(&[FieldClass::ModulePath]),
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
                            (0, 1, super::Fields::of(&[FieldClass::SyscallPayload]))
                        } else {
                            let class = capture_field_class(
                                entry.abi,
                                u32::from(entry.number.get()),
                                entry.argument,
                            );
                            (2, 3, super::Fields::of(&[class]))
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
        let key_str = if s.key.get() == NONE {
            ""
        } else {
            capture.string(s.key.get())
        };
        if let Some(path) = key_str
            .strip_prefix("debug information ")
            .or_else(|| key_str.strip_prefix("image cache "))
            && !check_text(FieldClass::ModulePath, path, &mut probe)
        {
            return false;
        }
        let val_id = s.value.get();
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
        let fields = super::Fields::of(&[class]);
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
            &mut capture.modules.iter().map(|m| m.path.get()),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.processes.is_empty()
        && !check_ids(
            FieldClass::ProcessName,
            &mut capture.processes.iter().map(|p| p.name.get()),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.threads.is_empty()
        && !check_ids(
            FieldClass::ThreadName,
            &mut capture.threads.iter().map(|t| t.name.get()),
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
                .iter()
                .map(|l| l.file.get())
                .chain(capture.functions.iter().map(|f| f.file.get()))
                .chain(capture.sites.iter().map(|s| s.file.get())),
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
                .iter()
                .map(|s| s.name.get())
                .chain(capture.zones.iter().map(|z| z.value.get()))
                .chain(capture.tasks.iter().map(|t| t.labels.get())),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.markers.is_empty()
        && !check_ids(
            FieldClass::MarkerText,
            &mut capture.markers.iter().map(|m| m.text.get()),
            &mut seen_ids,
        )
    {
        return false;
    }
    if !capture.syscall_notes.is_empty()
        && !check_ids(
            FieldClass::SyscallPath,
            &mut capture.syscall_notes.iter().map(|n| n.text.get()),
            &mut seen_ids,
        )
    {
        return false;
    }

    // 3. Syscall capture blobs and note blobs: prefilter the whole `syscall_blobs` buffer once.
    if !capture.syscall_blobs.is_empty() {
        let all_blob_fields = super::Fields::of(&[
            FieldClass::SyscallPath,
            FieldClass::SyscallString,
            FieldClass::SyscallPayload,
        ]);
        let any_blob_rules =
            sanitizer.active_rules_for_concat_blobs(&capture.syscall_blobs, all_blob_fields);
        if !any_blob_rules.is_empty() {
            for call in &capture.syscalls {
                let raw = capture.blob(call.captures.get(), call.captures_len.get());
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
                    let class = capture_field_class(call.abi, call.number.get(), cap.arg);
                    let fields = super::Fields::of(&[class]);
                    if sanitizer.would_change_bytes_active(fields, cap.bytes, &any_blob_rules) {
                        return false;
                    }
                }
            }
            let payload_fields = super::Fields::of(&[FieldClass::SyscallPayload]);
            for note in &capture.syscall_notes {
                let raw = capture.blob(note.blob.get(), note.blob_len.get());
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
