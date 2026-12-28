mod verbatim;

pub use verbatim::{
    capture_is_clean_for_sanitizer, decode_post_metadata, re_sanitize_sections_verbatim,
};

use std::borrow::Cow;
use std::collections::BTreeMap;

use foldhash::HashMap;

use microscope_capture::capture::Capture;
use microscope_capture::capture::records::{FrameKind, NONE, captures_iter};
use microscope_capture::object::{
    ChunkData, DEFAULT_ZSTD_LEVEL, DimensionRow, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError,
    ObjectKind, ObjectLevel, ObjectWriter, PartKind, PartSpec, SanitizerCountRow, Signal, TimeUnit,
    encode_tables, merge_chunks, round_capture_times,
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

fn capture_field_class(abi: u8, number: u32, arg: u8) -> FieldClass {
    let spec_arg = Abi::from_code(abi)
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

struct SanitizeCtx<'a> {
    old: &'a Capture,
    strings: StringsBuilder,
    tally: Tally,
    str_cache: StringSanitizeCache,
    sanitizer: &'a Sanitizer,
}

impl<'a> SanitizeCtx<'a> {
    fn new(old: &'a Capture, sanitizer: &'a Sanitizer) -> Self {
        Self {
            old,
            strings: StringsBuilder::default(),
            tally: Tally::default(),
            str_cache: StringSanitizeCache::new(),
            sanitizer,
        }
    }

    fn copy(&mut self, id: u32) -> u32 {
        self.str_cache.copy(self.old, &mut self.strings, id)
    }

    fn string_id(&mut self, id: u32, class: Option<FieldClass>) -> (u32, bool) {
        sanitize_string_id(
            self.old,
            &mut self.strings,
            id,
            class,
            self.sanitizer,
            &mut self.tally,
            &mut self.str_cache,
        )
    }

    fn sanitize_settings(&mut self) -> microscope_capture::capture::records::SettingsTable {
        let mut sanitized_args_by_scope: BTreeMap<String, (u32, Vec<String>)> = BTreeMap::new();
        for s in &self.old.settings {
            let key_str = self.old.string(s.key);
            if let Some(scope) = arg_setting_suffix(key_str, "arguments")
                .or_else(|| arg_setting_suffix(key_str, "argv"))
            {
                let (new_val, parsed) = sanitize_arguments_setting(
                    self.old,
                    &mut self.strings,
                    s.value,
                    self.sanitizer,
                    &mut self.tally,
                );
                if let Some(args) = parsed {
                    sanitized_args_by_scope.insert(scope, (new_val, args));
                }
            }
        }

        self.old
            .settings
            .iter()
            .filter_map(|s| {
                let key_str = self.old.string(s.key);
                let key = if s.key == NONE {
                    NONE
                } else {
                    sanitize_setting_key(
                        &mut self.strings,
                        key_str,
                        self.sanitizer,
                        &mut self.tally,
                    )?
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
                        let final_text = match self.sanitizer.text(
                            FieldClass::ProcessArgs,
                            &joined,
                            &mut self.tally,
                        ) {
                            Outcome::Kept => Some(joined),
                            Outcome::Replaced(changed) => Some(changed),
                            Outcome::DropField | Outcome::DropRecord => None,
                        };
                        final_text.map_or(NONE, |t| {
                            self.strings
                                .push(t.split('\0').next().unwrap_or_default())
                                .map_or(NONE, |StrId(i)| i)
                        })
                    }
                } else {
                    match setting_field_class(key_str) {
                        Some(FieldClass::ProcessArgs) => {
                            sanitize_arguments_setting(
                                self.old,
                                &mut self.strings,
                                s.value,
                                self.sanitizer,
                                &mut self.tally,
                            )
                            .0
                        }
                        class => {
                            let (val, drop_record) = self.string_id(s.value, class);
                            if drop_record {
                                return None;
                            }
                            val
                        }
                    }
                };
                Some(microscope_capture::capture::records::Setting { key, value })
            })
            .collect()
    }

    fn sanitize_entity_tables(
        &mut self,
    ) -> (
        microscope_capture::capture::records::ModulesTable,
        microscope_capture::capture::records::ProcessesTable,
        microscope_capture::capture::records::ThreadsTable,
        microscope_capture::capture::records::FramesTable,
    ) {
        let modules = self
            .old
            .modules
            .iter()
            .map(|m| {
                let path = self.string_id(m.path, Some(FieldClass::ModulePath)).0;
                let build_id = self.copy(m.build_id);
                microscope_capture::capture::records::Module {
                    path,
                    build_id,
                    ..m
                }
            })
            .collect();

        let processes = self
            .old
            .processes
            .iter()
            .map(|p| {
                let name = self.string_id(p.name, Some(FieldClass::ProcessName)).0;
                microscope_capture::capture::records::Process { name, ..p }
            })
            .collect();

        let threads = self
            .old
            .threads
            .iter()
            .map(|t| {
                let name = self.string_id(t.name, Some(FieldClass::ThreadName)).0;
                microscope_capture::capture::records::Thread { name, ..t }
            })
            .collect();

        let frames = self
            .old
            .frames
            .iter()
            .map(|f| {
                let address = match FrameKind::from_number(f.kind) {
                    Some(kind) if kind.named() => {
                        let old_id = u32::try_from(f.address).unwrap_or(NONE);
                        u64::from(self.copy(old_id))
                    }
                    _ => f.address,
                };
                microscope_capture::capture::records::Frame { address, ..f }
            })
            .collect();

        (modules, processes, threads, frames)
    }

    fn sanitize_symbol_and_zone_tables(
        &mut self,
    ) -> (
        microscope_capture::capture::records::LinesTable,
        microscope_capture::capture::records::FunctionsTable,
        microscope_capture::capture::records::SitesTable,
        microscope_capture::capture::records::ZonesTable,
        microscope_capture::capture::records::ZoneRangesTable,
    ) {
        let lines = self
            .old
            .lines
            .iter()
            .map(|l| {
                let file = self.string_id(l.file, Some(FieldClass::SourcePath)).0;
                microscope_capture::capture::records::Line { file, ..l }
            })
            .collect();

        let functions = self
            .old
            .functions
            .iter()
            .map(|f| {
                let name = self.copy(f.name);
                let file = self.string_id(f.file, Some(FieldClass::SourcePath)).0;
                microscope_capture::capture::records::Function { name, file, ..f }
            })
            .collect();

        let sites = self
            .old
            .sites
            .iter()
            .map(|s| {
                let name = self.string_id(s.name, Some(FieldClass::ZoneText)).0;
                let file = self.string_id(s.file, Some(FieldClass::SourcePath)).0;
                microscope_capture::capture::records::Site { name, file, ..s }
            })
            .collect();

        let mut zones =
            microscope_capture::capture::records::ZonesTable::with_capacity(self.old.zones.len());
        let mut zone_ranges = microscope_capture::capture::records::ZoneRangesTable::with_capacity(
            self.old.zone_ranges.len(),
        );
        for range in &self.old.zone_ranges {
            let start = u32::try_from(zones.len()).unwrap_or(u32::MAX);
            for zone in self.old.range_zones(range) {
                let (value, drop_record) = self.string_id(zone.value, Some(FieldClass::ZoneText));
                if !drop_record {
                    zones.push(microscope_capture::capture::records::Zone { value, ..zone });
                }
            }
            let count = u32::try_from(zones.len())
                .unwrap_or(u32::MAX)
                .saturating_sub(start);
            if count > 0 {
                zone_ranges.push(microscope_capture::capture::records::ZoneRange {
                    thread: range.thread,
                    depth: range.depth,
                    start,
                    count,
                });
            }
        }

        (lines, functions, sites, zones, zone_ranges)
    }

    fn sanitize_marker_and_task_tables(
        &mut self,
    ) -> (
        microscope_capture::capture::records::MarkersTable,
        microscope_capture::capture::records::TasksTable,
        microscope_capture::capture::records::TaskWaitsTable,
    ) {
        let markers = self
            .old
            .markers
            .iter()
            .filter_map(|m| {
                let (text, drop_record) = self.string_id(m.text, Some(FieldClass::MarkerText));
                (!drop_record).then_some(microscope_capture::capture::records::Marker { text, ..m })
            })
            .collect();

        let tasks = self
            .old
            .tasks
            .iter()
            .map(|t| {
                let runtime = self.copy(t.runtime);
                let labels = self.string_id(t.labels, Some(FieldClass::ZoneText)).0;
                microscope_capture::capture::records::Task {
                    runtime,
                    labels,
                    ..t
                }
            })
            .collect();

        let task_waits = self
            .old
            .task_waits
            .iter()
            .map(|w| {
                let state = self.copy(w.state);
                microscope_capture::capture::records::TaskWait { state, ..w }
            })
            .collect();

        (markers, tasks, task_waits)
    }

    fn sanitize_syscalls(
        &mut self,
    ) -> (
        microscope_capture::capture::records::SyscallsTable,
        Vec<u8>,
        Vec<u32>,
    ) {
        let blob_fields = super::Fields::of(&[
            FieldClass::SyscallPayload,
            FieldClass::SyscallPath,
            FieldClass::SyscallString,
        ]);
        let active_blob_rules = if self.old.syscall_blobs.is_empty() {
            Vec::new()
        } else {
            self.sanitizer
                .active_rules_for_concat_blobs(&self.old.syscall_blobs, blob_fields)
        };

        let mut syscalls = microscope_capture::capture::records::SyscallsTable::with_capacity(
            self.old.syscalls.len(),
        );
        let mut syscall_blobs = Vec::with_capacity(self.old.syscall_blobs.len());
        let mut kept_before = Vec::with_capacity(self.old.syscalls.len() + 1);
        kept_before.push(0_u32);

        for call in &self.old.syscalls {
            let bytes = self.old.blob(call.captures, call.captures_len);
            if bytes.is_empty() {
                syscalls.push(microscope_capture::capture::records::Syscall {
                    captures: NONE,
                    captures_len: 0,
                    ..call
                });
                kept_before.push(u32::try_from(syscalls.len()).unwrap_or(u32::MAX));
                continue;
            }

            match sanitize_syscall_capture_blob(
                call.abi,
                call.number,
                bytes,
                self.sanitizer,
                &active_blob_rules,
                &mut self.tally,
            ) {
                BlobSanitizeResult::Malformed => {
                    syscalls.push(microscope_capture::capture::records::Syscall {
                        captures: NONE,
                        captures_len: 0,
                        ..call
                    });
                }
                BlobSanitizeResult::DropCall => {}
                BlobSanitizeResult::Keep(final_bytes) => {
                    let (captures, captures_len) = if final_bytes.is_empty() {
                        (NONE, 0)
                    } else {
                        let start = u32::try_from(syscall_blobs.len()).unwrap_or(u32::MAX);
                        let len = u32::try_from(final_bytes.len()).unwrap_or(u32::MAX);
                        syscall_blobs.extend_from_slice(&final_bytes);
                        (start, len)
                    };
                    syscalls.push(microscope_capture::capture::records::Syscall {
                        captures,
                        captures_len,
                        ..call
                    });
                }
            }
            kept_before.push(u32::try_from(syscalls.len()).unwrap_or(u32::MAX));
        }

        (syscalls, syscall_blobs, kept_before)
    }

    fn sanitize_syscall_notes(
        &mut self,
        syscall_blobs: &mut Vec<u8>,
        kept_before: &[u32],
        syscalls_len: usize,
    ) -> microscope_capture::capture::records::SyscallNotesTable {
        let mut syscall_notes =
            microscope_capture::capture::records::SyscallNotesTable::with_capacity(
                self.old.syscall_notes.len(),
            );
        for note in &self.old.syscall_notes {
            let (text, drop_text) = self.string_id(note.text, Some(FieldClass::SyscallPath));
            if drop_text {
                continue;
            }

            let old_blob = self.old.blob(note.blob, note.blob_len);
            let (blob, blob_len) = if old_blob.is_empty() {
                (NONE, 0)
            } else {
                match self
                    .sanitizer
                    .bytes(FieldClass::SyscallPayload, old_blob, &mut self.tally)
                {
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
                .get(note.calls as usize)
                .copied()
                .unwrap_or_else(|| u32::try_from(syscalls_len).unwrap_or(u32::MAX));
            syscall_notes.push(microscope_capture::capture::records::SyscallNote {
                text,
                blob,
                blob_len,
                calls: mapped_calls,
                ..note
            });
        }
        syscall_notes
    }
}

enum BlobSanitizeResult<'a> {
    Malformed,
    DropCall,
    Keep(Cow<'a, [u8]>),
}

fn sanitize_syscall_capture_blob<'a>(
    abi: u8,
    number: u32,
    bytes: &'a [u8],
    sanitizer: &Sanitizer,
    active_blob_rules: &[usize],
    tally: &mut Tally,
) -> BlobSanitizeResult<'a> {
    let mut any_changed = false;
    let mut rebuilt: Vec<u8> = Vec::new();
    let mut seen_bytes = 0_usize;

    for item in captures_iter(bytes) {
        let Some(cap) = item else {
            return BlobSanitizeResult::Malformed;
        };
        let cap_wire_len = 12 + cap.bytes.len();
        let sanitized_bytes: Cow<'_, [u8]> = if cap.bytes.is_empty() || active_blob_rules.is_empty()
        {
            Cow::Borrowed(cap.bytes)
        } else {
            let class = capture_field_class(abi, number, cap.arg);
            match sanitizer.bytes_active(class, cap.bytes, tally, active_blob_rules) {
                Outcome::Kept => Cow::Borrowed(cap.bytes),
                Outcome::Replaced(changed) => {
                    any_changed = true;
                    Cow::Owned(changed)
                }
                Outcome::DropField => {
                    any_changed = true;
                    Cow::Borrowed(&[])
                }
                Outcome::DropRecord => return BlobSanitizeResult::DropCall,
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

    if any_changed {
        BlobSanitizeResult::Keep(Cow::Owned(rebuilt))
    } else {
        BlobSanitizeResult::Keep(Cow::Borrowed(bytes))
    }
}

fn sanitize_dimensions(
    dimensions: Vec<DimensionRow>,
    sanitizer: &Sanitizer,
    tally: &mut Tally,
) -> Vec<DimensionRow> {
    dimensions
        .into_iter()
        .filter_map(|dim| {
            let Some(class) = dimension_field_class(&dim.name) else {
                return Some(dim);
            };
            match sanitizer.text(class, &dim.value, tally) {
                Outcome::Kept => Some(dim),
                Outcome::Replaced(value) => Some(DimensionRow { value, ..dim }),
                Outcome::DropField => Some(DimensionRow {
                    value: String::new(),
                    ..dim
                }),
                Outcome::DropRecord => None,
            }
        })
        .collect()
}

fn merge_sanitizer_counts(
    existing: Vec<SanitizerCountRow>,
    sanitizer: &Sanitizer,
    tally: &Tally,
) -> Vec<SanitizerCountRow> {
    let mut counts_map: BTreeMap<(String, u16), u64> = BTreeMap::new();
    for row in existing {
        *counts_map.entry((row.rule, row.field)).or_default() += row.fired;
    }
    for (rule, class, fired) in sanitizer.fired_by_field(tally) {
        if fired > 0 {
            *counts_map
                .entry((rule.to_owned(), class.number()))
                .or_default() += fired;
        }
    }
    counts_map
        .into_iter()
        .map(|((rule, field), fired)| SanitizerCountRow { rule, field, fired })
        .collect()
}

/// Sanitizes a capture chunk and rebuilds its string and blob pools.
///
/// Rounds timestamps to `time_unit` and remaps `SyscallNote::calls` indices
/// whenever syscalls are dropped.
#[must_use]
pub fn sanitize_chunk(
    mut raw: ChunkData,
    time_unit: TimeUnit,
    sanitizer: &Sanitizer,
) -> SanitizedChunk {
    round_capture_times(&mut raw.capture, time_unit);

    let old = raw.capture;
    let mut ctx = SanitizeCtx::new(&old, sanitizer);
    let settings = ctx.sanitize_settings();
    let (modules, processes, threads, frames) = ctx.sanitize_entity_tables();
    let (lines, functions, sites, zones, zone_ranges) = ctx.sanitize_symbol_and_zone_tables();
    let (markers, tasks, task_waits) = ctx.sanitize_marker_and_task_tables();
    let (syscalls, mut syscall_blobs, kept_before) = ctx.sanitize_syscalls();
    let syscall_notes =
        ctx.sanitize_syscall_notes(&mut syscall_blobs, &kept_before, syscalls.len());
    let dimensions = sanitize_dimensions(raw.dimensions, sanitizer, &mut ctx.tally);
    let sanitizer_counts = merge_sanitizer_counts(raw.sanitizer_counts, sanitizer, &ctx.tally);
    let strings = ctx.strings;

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
