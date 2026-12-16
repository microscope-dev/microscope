//! Export a [`Capture`] to the gzipped `pprof` protobuf format (`perftools.profiles.Profile`).

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use foldhash::HashMap;
use prost::Message as _;

use super::Capture;
use super::records::{FrameKind, NONE, Truncation};

/// `perftools.profiles.Profile` from `google/pprof/proto/profile.proto`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Profile {
    #[prost(message, repeated, tag = "1")]
    pub sample_type: Vec<ValueType>,
    #[prost(message, repeated, tag = "2")]
    pub sample: Vec<Sample>,
    #[prost(message, repeated, tag = "3")]
    pub mapping: Vec<Mapping>,
    #[prost(message, repeated, tag = "4")]
    pub location: Vec<Location>,
    #[prost(message, repeated, tag = "5")]
    pub function: Vec<Function>,
    #[prost(string, repeated, tag = "6")]
    pub string_table: Vec<String>,
    #[prost(int64, tag = "9")]
    pub time_nanos: i64,
    #[prost(int64, tag = "10")]
    pub duration_nanos: i64,
    #[prost(message, optional, tag = "11")]
    pub period_type: Option<ValueType>,
    #[prost(int64, tag = "12")]
    pub period: i64,
    #[prost(int64, repeated, tag = "13")]
    pub comment: Vec<i64>,
    #[prost(int64, tag = "14")]
    pub default_sample_type: i64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct ValueType {
    #[prost(int64, tag = "1")]
    pub r#type: i64,
    #[prost(int64, tag = "2")]
    pub unit: i64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Sample {
    #[prost(uint64, repeated, tag = "1")]
    pub location_id: Vec<u64>,
    #[prost(int64, repeated, tag = "2")]
    pub value: Vec<i64>,
    #[prost(message, repeated, tag = "3")]
    pub label: Vec<Label>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Label {
    #[prost(int64, tag = "1")]
    pub key: i64,
    #[prost(int64, tag = "2")]
    pub str: i64,
    #[prost(int64, tag = "3")]
    pub num: i64,
    #[prost(int64, tag = "4")]
    pub num_unit: i64,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "matches perftools.profiles.Mapping proto fields"
)]
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Mapping {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(uint64, tag = "2")]
    pub memory_start: u64,
    #[prost(uint64, tag = "3")]
    pub memory_limit: u64,
    #[prost(uint64, tag = "4")]
    pub file_offset: u64,
    #[prost(int64, tag = "5")]
    pub filename: i64,
    #[prost(int64, tag = "6")]
    pub build_id: i64,
    #[prost(bool, tag = "7")]
    pub has_functions: bool,
    #[prost(bool, tag = "8")]
    pub has_filenames: bool,
    #[prost(bool, tag = "9")]
    pub has_line_numbers: bool,
    #[prost(bool, tag = "10")]
    pub has_inline_frames: bool,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Location {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(uint64, tag = "2")]
    pub mapping_id: u64,
    #[prost(uint64, tag = "3")]
    pub address: u64,
    #[prost(message, repeated, tag = "4")]
    pub line: Vec<Line>,
    #[prost(bool, tag = "5")]
    pub is_folded: bool,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Line {
    #[prost(uint64, tag = "1")]
    pub function_id: u64,
    #[prost(int64, tag = "2")]
    pub line: i64,
    #[prost(int64, tag = "3")]
    pub column: i64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct Function {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(int64, tag = "2")]
    pub name: i64,
    #[prost(int64, tag = "3")]
    pub system_name: i64,
    #[prost(int64, tag = "4")]
    pub filename: i64,
    #[prost(int64, tag = "5")]
    pub start_line: i64,
}

/// Filters and metric metadata for [`encode`] and [`write_gz`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// Keep only these 0-based `Capture::threads` rows when set.
    pub threads: Option<Vec<u32>>,
    /// Keep only this 0-based event index in multi-event captures when set.
    pub event: Option<u32>,
    /// Sample metric name (defaults from capture settings, e.g. `"cpu"`).
    pub value_type: Option<String>,
    /// Sample metric unit (defaults from capture settings, e.g. `"nanoseconds"`).
    pub value_unit: Option<String>,
}

/// Converts a [`Capture`] into a `pprof` [`Profile`] message.
#[must_use]
pub fn encode(capture: &Capture, options: &Options) -> Profile {
    let mut encoder = Encoder::new(capture);
    encoder.build(options)
}

/// Encodes `capture` as a gzip-compressed `pprof` `.pb.gz` stream.
///
/// # Errors
///
/// Returns any I/O error from compressing or writing to `out`.
pub fn write_gz(capture: &Capture, options: &Options, out: impl io::Write) -> io::Result<()> {
    let bytes = encode(capture, options).encode_to_vec();
    let mut gz = GzEncoder::new(out, Compression::default());
    gz.write_all(&bytes)?;
    gz.finish()?;
    Ok(())
}

/// Decodes a gzip-compressed `pprof` `.pb.gz` byte slice.
///
/// # Errors
///
/// Returns an I/O error if gzip decompression or protobuf decoding fails.
pub fn decode_gz(bytes: &[u8]) -> io::Result<Profile> {
    let mut decoder = GzDecoder::new(bytes);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw)?;
    Profile::decode(raw.as_slice())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

struct StringTable {
    entries: Vec<String>,
    index: HashMap<String, i64>,
}

impl StringTable {
    fn new() -> Self {
        let mut index = HashMap::default();
        index.insert(String::new(), 0);
        Self {
            entries: vec![String::new()],
            index,
        }
    }

    fn intern(&mut self, text: &str) -> i64 {
        if let Some(&id) = self.index.get(text) {
            return id;
        }
        let id = i64::try_from(self.entries.len()).unwrap_or(i64::MAX);
        let owned = text.to_owned();
        self.entries.push(owned.clone());
        self.index.insert(owned, id);
        id
    }
}

struct ModuleMapping {
    id: u64,
    bias: u64,
}

struct Encoder<'a> {
    capture: &'a Capture,
    strings: StringTable,
    mappings: Vec<Mapping>,
    module_mappings: HashMap<u32, ModuleMapping>,
    functions: Vec<Function>,
    function_ids: HashMap<(i64, i64, i64), u64>,
    locations: Vec<Location>,
    location_ids: HashMap<u32, u64>,
}

impl<'a> Encoder<'a> {
    fn new(capture: &'a Capture) -> Self {
        Self {
            capture,
            strings: StringTable::new(),
            mappings: Vec::new(),
            module_mappings: HashMap::default(),
            functions: Vec::new(),
            function_ids: HashMap::default(),
            locations: Vec::new(),
            location_ids: HashMap::default(),
        }
    }

    fn build(&mut self, options: &Options) -> Profile {
        let (value_type_name, value_unit_name) = metric_names(self.capture, options);
        let samples_str = self.strings.intern("samples");
        let count_str = self.strings.intern("count");
        let value_type_str = self.strings.intern(&value_type_name);
        let value_unit_str = self.strings.intern(&value_unit_name);

        self.seed_mappings();
        let samples = self.collect_samples(options);

        let (start, end) = self.capture.span();
        let duration_nanos = end.saturating_sub(start).max(0);
        let (period_type, period) = self.period(&value_type_name, &value_unit_name);
        let comment = self.comments();

        Profile {
            sample_type: vec![
                ValueType {
                    r#type: samples_str,
                    unit: count_str,
                },
                ValueType {
                    r#type: value_type_str,
                    unit: value_unit_str,
                },
            ],
            sample: samples,
            mapping: std::mem::take(&mut self.mappings),
            location: std::mem::take(&mut self.locations),
            function: std::mem::take(&mut self.functions),
            string_table: std::mem::take(&mut self.strings.entries),
            time_nanos: 0,
            duration_nanos,
            period_type,
            period,
            comment,
            default_sample_type: value_type_str,
        }
    }

    fn seed_mappings(&mut self) {
        let program = self.capture.setting("program").unwrap_or("");
        let mut first_mapping: HashMap<u32, usize> = HashMap::default();
        for (idx, mapping) in self.capture.mappings.iter().enumerate() {
            first_mapping.entry(mapping.module.get()).or_insert(idx);
        }

        // Order the main program module first per pprof convention (`mapping[0]`).
        let mut order: Vec<usize> = (0..self.capture.modules.len()).collect();
        if !program.is_empty()
            && let Some(pos) = order.iter().position(|&idx| {
                self.capture.string(self.capture.modules[idx].path.get()) == program
            })
        {
            let main = order.remove(pos);
            order.insert(0, main);
        }

        for module_idx in order {
            let Some(module_row) = u32::try_from(module_idx).ok() else {
                continue;
            };
            let module = &self.capture.modules[module_idx];
            let id = (self.mappings.len() + 1) as u64;
            let (memory_start, memory_limit, file_offset, bias) =
                first_mapping.get(&module_row).map_or_else(
                    || (0, module.size.get(), 0, 0),
                    |&idx| {
                        let row = &self.capture.mappings[idx];
                        (
                            row.start.get(),
                            row.end.get(),
                            row.file_offset.get(),
                            row.bias.get(),
                        )
                    },
                );
            let filename = self.strings.intern(self.capture.string(module.path.get()));
            let build_id = self
                .strings
                .intern(self.capture.string(module.build_id.get()));

            self.mappings.push(Mapping {
                id,
                memory_start,
                memory_limit,
                file_offset,
                filename,
                build_id,
                has_functions: false,
                has_filenames: false,
                has_line_numbers: false,
                has_inline_frames: false,
            });
            self.module_mappings
                .insert(module_row, ModuleMapping { id, bias });
        }
    }

    fn collect_samples(&mut self, options: &Options) -> Vec<Sample> {
        let filter_events = options
            .event
            .filter(|_| !self.capture.sample_events.is_empty());

        // Aggregate by (stack_id, thread_row) so repeated stacks sum cleanly while
        // preserving per-thread labels for `-tagfocus`.
        let mut aggregated: BTreeMap<(u32, u32), (u64, u64)> = BTreeMap::new();
        for range in &self.capture.sample_ranges {
            let thread_row = range.thread.get();
            if options
                .threads
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(&thread_row))
            {
                continue;
            }
            let samples = self.capture.thread_samples(range);
            let events = self.capture.thread_sample_events(range);
            for (idx, sample) in samples.iter().enumerate() {
                if let Some(wanted) = filter_events
                    && events.get(idx).copied() != Some(wanted)
                {
                    continue;
                }
                let stack = sample.stack.get();
                if stack == NONE {
                    continue;
                }
                let entry = aggregated.entry((stack, thread_row)).or_default();
                entry.0 = entry.0.saturating_add(1);
                entry.1 = entry.1.saturating_add(sample.weight.get());
            }
        }

        let pid_key = self.strings.intern("pid");
        let tid_key = self.strings.intern("tid");
        let thread_key = self.strings.intern("thread");

        let mut out = Vec::with_capacity(aggregated.len());
        for ((stack, thread_row), (count, weight)) in aggregated {
            let location_id: Vec<u64> = self
                .capture
                .stack_frames(stack)
                .map(|frame| self.location(frame))
                .collect();
            if location_id.is_empty() {
                continue;
            }

            let mut label = Vec::new();
            if let Some(thread) = self.capture.threads.get(thread_row as usize) {
                if let Some(process) = self.capture.processes.get(thread.process.get() as usize) {
                    label.push(Label {
                        key: pid_key,
                        str: 0,
                        num: i64::from(process.pid.get()),
                        num_unit: 0,
                    });
                }
                label.push(Label {
                    key: tid_key,
                    str: 0,
                    num: i64::from(thread.tid.get()),
                    num_unit: 0,
                });
                let name = self.capture.string(thread.name.get());
                if !name.is_empty() {
                    let str_id = self.strings.intern(name);
                    label.push(Label {
                        key: thread_key,
                        str: str_id,
                        num: 0,
                        num_unit: 0,
                    });
                }
            }

            out.push(Sample {
                location_id,
                value: vec![clamp_i64(count), clamp_i64(weight)],
                label,
            });
        }
        out
    }

    fn location(&mut self, frame_idx: u32) -> u64 {
        if let Some(&id) = self.location_ids.get(&frame_idx) {
            return id;
        }

        let record = self.capture.frame(frame_idx);
        let kind = FrameKind::from_number(record.kind).unwrap_or(FrameKind::Native);
        let module_row = record.module.get();

        let (mapping_id, address) = if kind == FrameKind::Native && module_row != NONE {
            self.module_mappings.get(&module_row).map_or_else(
                || (0, record.address.get()),
                |mapped| (mapped.id, mapped.bias.wrapping_add(record.address.get())),
            )
        } else if kind == FrameKind::Native {
            (0, record.address.get())
        } else {
            (0, 0)
        };

        let lines = if kind == FrameKind::Truncated {
            vec![self.truncated_line(record.address.get(), module_row)]
        } else {
            self.symbolized_lines(frame_idx, kind, record.address.get(), mapping_id)
        };

        let id = (self.locations.len() + 1) as u64;
        self.locations.push(Location {
            id,
            mapping_id,
            address,
            line: lines,
            is_folded: false,
        });
        self.location_ids.insert(frame_idx, id);
        id
    }

    fn truncated_line(&mut self, address: u64, module_row: u32) -> Line {
        let reason =
            Truncation::from_number(address).map_or("truncated stack", Truncation::describe);
        let label = if module_row != NONE
            && let Some(module) = self.capture.modules.get(module_row as usize)
        {
            let path = self.capture.string(module.path.get());
            let base = path.rsplit('/').next().unwrap_or(path);
            if base.is_empty() {
                format!("[{reason}]")
            } else {
                format!("[{reason}: {base}]")
            }
        } else {
            format!("[{reason}]")
        };
        let function_id = self.function(&label, "", 0);
        Line {
            function_id,
            line: 0,
            column: 0,
        }
    }

    fn symbolized_lines(
        &mut self,
        frame_idx: u32,
        kind: FrameKind,
        raw_address: u64,
        mapping_id: u64,
    ) -> Vec<Line> {
        let recorded = self.capture.frame_lines(frame_idx);
        let has_inlines = recorded.len() > 1;
        let mut saw_file = false;
        let mut saw_line = false;
        let mut lines = Vec::with_capacity(recorded.len().max(1));

        for entry in recorded {
            let func_row = entry.function.get();
            let (name, start_line, default_file) = self
                .capture
                .functions
                .get(func_row as usize)
                .map_or(("", 0, ""), |func| {
                    (
                        self.capture.string(func.name.get()),
                        i64::from(func.line.get()),
                        self.capture.string(func.file.get()),
                    )
                });
            let file_str = self.capture.string(entry.file.get());
            let file = if file_str.is_empty() {
                default_file
            } else {
                file_str
            };
            saw_file |= !file.is_empty();
            let line_no = i64::from(entry.number.get());
            saw_line |= line_no > 0;
            let function_id = self.function(name, file, start_line);
            lines.push(Line {
                function_id,
                line: line_no,
                column: i64::from(entry.column.get()),
            });
        }

        if lines.is_empty() {
            let fallback = if kind.named()
                && let Ok(str_id) = u32::try_from(raw_address)
            {
                let name = self.capture.string(str_id);
                if name.is_empty() {
                    format!("{raw_address:#x}")
                } else {
                    name.to_owned()
                }
            } else {
                format!("{raw_address:#x}")
            };
            let function_id = self.function(&fallback, "", 0);
            lines.push(Line {
                function_id,
                line: 0,
                column: 0,
            });
        } else if mapping_id > 0
            && let Some(mapping) = usize::try_from(mapping_id - 1)
                .ok()
                .and_then(|idx| self.mappings.get_mut(idx))
        {
            mapping.has_functions = true;
            mapping.has_filenames |= saw_file;
            mapping.has_line_numbers |= saw_line;
            mapping.has_inline_frames |= has_inlines;
        }
        lines
    }

    fn function(&mut self, name: &str, filename: &str, start_line: i64) -> u64 {
        let name_id = self.strings.intern(name);
        let file_id = self.strings.intern(filename);
        let key = (name_id, file_id, start_line);
        if let Some(&id) = self.function_ids.get(&key) {
            return id;
        }
        let id = (self.functions.len() + 1) as u64;
        self.functions.push(Function {
            id,
            name: name_id,
            system_name: name_id,
            filename: file_id,
            start_line,
        });
        self.function_ids.insert(key, id);
        id
    }

    fn period(&mut self, value_type: &str, value_unit: &str) -> (Option<ValueType>, i64) {
        if value_unit != "nanoseconds" {
            return (None, 0);
        }
        let Some(source) = self.capture.setting("source") else {
            return (None, 0);
        };
        let Some(hz) = parse_hz(source) else {
            return (None, 0);
        };
        let period = i64::try_from(1_000_000_000_u64 / hz).unwrap_or(0);
        let type_id = self.strings.intern(value_type);
        let unit_id = self.strings.intern(value_unit);
        (
            Some(ValueType {
                r#type: type_id,
                unit: unit_id,
            }),
            period,
        )
    }

    fn comments(&mut self) -> Vec<i64> {
        let mut out = vec![self.strings.intern("exported by microscope")];
        if let Some(program) = self.capture.setting("program") {
            out.push(self.strings.intern(&format!("program: {program}")));
        }
        if let Some(source) = self.capture.setting("source") {
            out.push(self.strings.intern(&format!("source: {source}")));
        }
        out
    }
}

fn metric_names(capture: &Capture, options: &Options) -> (String, String) {
    let unit = options.value_unit.clone().unwrap_or_else(|| {
        capture
            .setting("weight")
            .unwrap_or("nanoseconds")
            .to_owned()
    });
    let name = options.value_type.clone().unwrap_or_else(|| {
        if unit == "nanoseconds" {
            "cpu".to_owned()
        } else {
            unit.clone()
        }
    });
    (name, unit)
}

fn parse_hz(source: &str) -> Option<u64> {
    let mut parts = source.split_whitespace();
    let mut prev = "";
    for part in parts.by_ref() {
        if part.eq_ignore_ascii_case("hz") {
            return prev.parse::<u64>().ok().filter(|&hz| hz > 0);
        }
        prev = part;
    }
    None
}

fn clamp_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::builder::{CaptureBuilder, LineInput};
    use crate::capture::records::Mapping as CaptureMapping;
    use crate::model::{Pid, Tid};

    fn decode(bytes: &[u8]) -> Profile {
        decode_gz(bytes).expect("decode pprof .pb.gz")
    }

    fn sample_capture() -> Capture {
        let mut builder = CaptureBuilder::new();
        builder.setting("program", "/usr/bin/cocoon");
        builder.setting("source", "cpu-clock at 997 Hz");
        builder.setting("weight", "nanoseconds");
        builder.setting("start", "1000");
        builder.setting("end", "6000");

        let lib = builder.module("/lib/libsqlite3.so", Some("build-lib"), [0; 16], 0x2000);
        let main = builder.module("/usr/bin/cocoon", Some("build-main"), [0; 16], 0x4000);
        let pid = Pid::new(1234);
        let proc_row = builder.process(pid, 1000);
        builder.process_name(proc_row, "cocoon");
        let t1 = builder.thread(pid, Tid::new(1235), 1000);
        builder.thread_name(t1, "worker-1");
        let t2 = builder.thread(pid, Tid::new(1236), 1000);
        builder.thread_name(t2, "worker-2");

        builder.mapping(CaptureMapping {
            process: proc_row.into(),
            module: main.into(),
            start: 0x0040_0000_u64.into(),
            end: 0x0040_4000_u64.into(),
            file_offset: 0_u64.into(),
            bias: 0x0040_0000_u64.into(),
            time: 1000_i64.into(),
        });

        let root_frame = builder.frame(FrameKind::Native, main, 0x100, 0);
        builder.symbolize(
            root_frame,
            main,
            &[LineInput {
                function: "main.main",
                file: Some("main.go"),
                line: 42,
                column: 0,
                declared: Some(("main.go", 40)),
                role: 0,
            }],
        );
        let leaf_frame = builder.frame(FrameKind::Native, lib, 0x250, 0);
        builder.symbolize(
            leaf_frame,
            lib,
            &[
                LineInput {
                    function: "inline_helper",
                    file: Some("sqlite3.c"),
                    line: 12,
                    column: 3,
                    declared: Some(("sqlite3.c", 10)),
                    role: 0,
                },
                LineInput {
                    function: "sqlite3_step",
                    file: Some("sqlite3.c"),
                    line: 99,
                    column: 1,
                    declared: Some(("sqlite3.c", 80)),
                    role: 0,
                },
            ],
        );

        let full_stack = builder.stack(&[leaf_frame, root_frame]);
        builder.sample(t1, 1500, 1_000_000, full_stack, NONE);
        builder.sample(t1, 2500, 2_000_000, full_stack, NONE);
        builder.sample(t2, 3500, 500_000, full_stack, NONE);
        builder.finish()
    }

    #[test]
    fn encodes_gzipped_pprof_with_inline_frames_aggregation_and_labels() {
        let capture = sample_capture();
        let mut gz = Vec::new();
        write_gz(&capture, &Options::default(), &mut gz).expect("write_gz");

        let profile = decode(&gz);
        let str_at = |idx: i64| profile.string_table[usize::try_from(idx).unwrap()].as_str();

        assert_eq!(profile.string_table[0], "");
        assert_eq!(profile.duration_nanos, 5000);
        assert_eq!(profile.period, 1_000_000_000 / 997);
        assert_eq!(profile.sample_type.len(), 2);
        assert_eq!(str_at(profile.sample_type[0].r#type), "samples");
        assert_eq!(str_at(profile.sample_type[0].unit), "count");
        assert_eq!(str_at(profile.sample_type[1].r#type), "cpu");
        assert_eq!(str_at(profile.sample_type[1].unit), "nanoseconds");
        assert_eq!(str_at(profile.default_sample_type), "cpu");

        // Main program is placed at mapping[0].
        assert_eq!(profile.mapping.len(), 2);
        assert_eq!(str_at(profile.mapping[0].filename), "/usr/bin/cocoon");
        assert_eq!(str_at(profile.mapping[0].build_id), "build-main");
        assert_eq!(profile.mapping[0].memory_start, 0x0040_0000);
        assert!(profile.mapping[0].has_functions);
        assert!(profile.mapping[1].has_inline_frames);

        // Two aggregated samples (one per thread), leaf-first locations.
        assert_eq!(profile.sample.len(), 2);
        assert_eq!(profile.sample[0].value, vec![2, 3_000_000]);
        assert_eq!(profile.sample[1].value, vec![1, 500_000]);
        assert_eq!(profile.sample[0].location_id.len(), 2);

        let leaf_loc = profile
            .location
            .iter()
            .find(|loc| loc.id == profile.sample[0].location_id[0])
            .expect("leaf location");
        let root_loc = profile
            .location
            .iter()
            .find(|loc| loc.id == profile.sample[0].location_id[1])
            .expect("root location");
        assert_eq!(root_loc.address, 0x0040_0100);
        assert_eq!(leaf_loc.line.len(), 2);

        let fn_name = |fn_id: u64| {
            let func = profile.function.iter().find(|f| f.id == fn_id).unwrap();
            str_at(func.name)
        };
        assert_eq!(fn_name(leaf_loc.line[0].function_id), "inline_helper");
        assert_eq!(fn_name(leaf_loc.line[1].function_id), "sqlite3_step");
        assert_eq!(fn_name(root_loc.line[0].function_id), "main.main");

        let labels: Vec<(&str, &str, i64)> = profile.sample[0]
            .label
            .iter()
            .map(|l| (str_at(l.key), str_at(l.str), l.num))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("pid", "", 1234),
                ("tid", "", 1235),
                ("thread", "worker-1", 0)
            ]
        );
    }

    #[test]
    fn filters_threads_and_handles_unsymbolized_truncated_and_named_frames() {
        let mut builder = CaptureBuilder::new();
        let pid = Pid::new(10);
        let proc_row = builder.process(pid, 0);
        builder.process_name(proc_row, "app");
        let t1 = builder.thread(pid, Tid::new(11), 0);
        builder.thread_name(t1, "t1");
        let t2 = builder.thread(pid, Tid::new(12), 0);
        builder.thread_name(t2, "t2");

        let unmapped = builder.frame(FrameKind::Native, NONE, 0xdead_beef, 0);
        let trunc = builder.frame(
            FrameKind::Truncated,
            NONE,
            Truncation::StackSwitch as u64,
            0,
        );
        let kernel_name = builder.string("sys_read");
        let kernel = builder.frame(FrameKind::Kernel, NONE, u64::from(kernel_name), 0);

        let stack = builder.stack(&[kernel, unmapped, trunc]);

        builder.sample_with_event(t1, 100, 50, stack, NONE, 0);
        builder.sample_with_event(t1, 200, 75, stack, NONE, 1);
        builder.sample_with_event(t2, 300, 99, stack, NONE, 0);

        let capture = builder.finish();
        let profile = encode(
            &capture,
            &Options {
                threads: Some(vec![t1]),
                event: Some(1),
                value_type: Some("cycles".to_owned()),
                value_unit: Some("count".to_owned()),
            },
        );
        let str_at = |idx: i64| profile.string_table[usize::try_from(idx).unwrap()].as_str();
        let fn_of = |loc_id: u64| {
            let loc = profile.location.iter().find(|l| l.id == loc_id).unwrap();
            let func = profile
                .function
                .iter()
                .find(|f| f.id == loc.line[0].function_id)
                .unwrap();
            str_at(func.name)
        };

        assert_eq!(profile.sample.len(), 1);
        assert_eq!(profile.sample[0].value, vec![1, 75]);
        let names: Vec<&str> = profile.sample[0]
            .location_id
            .iter()
            .map(|&id| fn_of(id))
            .collect();
        assert_eq!(
            names,
            vec![
                "sys_read",
                "0xdeadbeef",
                "[frames before a stack switch not captured]"
            ]
        );
    }
}
