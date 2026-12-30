//! Per-process cache of V8 `Script` paths, `SharedFunctionInfo` names, and scanned line endings.
//!
//! Validates cached entries with `ScriptProof` and `FunctionProof` fingerprints to detect GC
//! relocation or object reuse, and incrementally scans source text for newline offsets on demand.

use std::collections::HashMap;
use std::sync::Arc;

use super::objects::{Object, Problem, Reader, address_at};
use crate::layout::{Constant, Field};

const MAX_ROWS: usize = 1 << 16;

#[derive(Debug, Default)]
pub(super) struct Table {
    scripts: HashMap<u64, Script>,
    functions: HashMap<u64, Function>,

    first_lines: HashMap<u64, (FunctionProof, Option<u32>)>,

    sources: HashMap<Arc<str>, Source>,
}

#[derive(Debug, Default)]
struct Source {
    length: u64,

    reads: Vec<u128>,

    ends: Vec<u64>,
    found: Vec<usize>,
}

impl Source {
    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass a read that was hashed, and `found` gains an entry with each \
                  hash, each a length of `ends` no less than the one before"
    )]
    fn read_ends(&self, read: usize) -> &[u64] {
        let from = read.checked_sub(1).map_or(0, |earlier| self.found[earlier]);
        &self.ends[from..self.found[read]]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScriptProof {
    id: i64,
    source: u64,
}

#[derive(Debug)]
struct Script {
    proof: ScriptProof,
    path: Option<Arc<str>>,
    lines: Lines,
}

#[derive(Debug, Default)]
struct Lines {
    ends: Vec<u64>,
    ends_word: Option<u64>,
    scanned: u64,
    complete: bool,

    same: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FunctionProof {
    script: u64,
    script_proof: ScriptProof,
    literal: i32,
}

#[derive(Debug)]
struct Function {
    proof: FunctionProof,
    name: Arc<str>,
}

impl Table {
    fn script(&mut self, reader: &Reader<'_>, script: Object) -> Result<&mut Script, Problem> {
        let proof = ScriptProof {
            id: reader.smi_field(script, Field::ScriptId)?,
            source: reader.field(script, Field::ScriptSource)?,
        };
        let fresh = self
            .scripts
            .get(&script.0)
            .is_none_or(|row| row.proof != proof);
        if fresh {
            if self.scripts.len() >= MAX_ROWS {
                self.scripts.clear();
            }
            let path = super::frames::script_name(reader, script)?
                .map(|name| super::frames::file_url_path(&name).unwrap_or(name).into());
            self.scripts.insert(
                script.0,
                Script {
                    proof,
                    path,
                    lines: Lines::default(),
                },
            );
        }
        self.scripts
            .get_mut(&script.0)
            .ok_or_else(|| "the script's row is missing".into())
    }

    pub(super) fn path(
        &mut self,
        reader: &Reader<'_>,
        script: Object,
    ) -> Result<Arc<str>, Problem> {
        let path = self.script(reader, script)?.path.clone();
        // What V8 writes in a stack trace for a script without a name.
        Ok(path.unwrap_or_else(|| "<anonymous>".into()))
    }

    pub(super) fn function_name(
        &mut self,
        reader: &Reader<'_>,
        shared: Object,
    ) -> Result<Arc<str>, Problem> {
        let Some(script) = super::frames::script(reader, shared)? else {
            return Ok(super::names::function_name(reader, shared)?.into());
        };
        let proof = function_proof(reader, shared, script)?;
        if let Some(row) = self.functions.get(&shared.0)
            && row.proof == proof
        {
            return Ok(Arc::clone(&row.name));
        }
        let name: Arc<str> = super::names::function_name(reader, shared)?.into();
        if self.functions.len() >= MAX_ROWS {
            self.functions.clear();
        }
        self.functions.insert(
            shared.0,
            Function {
                proof,
                name: Arc::clone(&name),
            },
        );
        Ok(name)
    }

    pub(super) fn first_line(
        &mut self,
        reader: &Reader<'_>,
        shared: Object,
        script: Object,
    ) -> Result<Option<u32>, Problem> {
        let proof = function_proof(reader, shared, script)?;
        if let Some(&(known, line)) = self.first_lines.get(&shared.0)
            && known == proof
        {
            return Ok(line);
        }
        let line = match super::tasks::start_position(reader, shared)? {
            Some(offset) => Some(self.line_column(reader, script, offset)?.0),
            None => None,
        };
        if self.first_lines.len() >= MAX_ROWS {
            self.first_lines.clear();
        }
        self.first_lines.insert(shared.0, (proof, line));
        Ok(line)
    }

    pub(super) fn line_column(
        &mut self,
        reader: &Reader<'_>,
        script: Object,
        offset: u64,
    ) -> Result<(u32, u32), Problem> {
        let path = self.script(reader, script)?.path.clone();
        let source = path.map(|path| {
            if self.sources.len() >= MAX_ROWS && !self.sources.contains_key(&path) {
                self.sources.clear();
            }
            self.sources.entry(path).or_default()
        });
        let row = self
            .scripts
            .get_mut(&script.0)
            .ok_or("the script's row is missing")?;
        row.lines.cover(reader, script, offset, source)?;
        let ends = &row.lines.ends;
        let line = ends.partition_point(|end| *end < offset);
        let start = line
            .checked_sub(1)
            .and_then(|previous| ends.get(previous))
            .map_or(0, |end| end + 1);
        let mut column = offset - start;
        if line == 0 {
            let first = reader.smi_field(script, Field::ScriptColumnOffset)?;
            column = column.saturating_add_signed(first);
        }
        let line_offset = reader.smi_field(script, Field::ScriptLineOffset)?;
        let line = i64::try_from(line)
            .ok()
            .and_then(|line| line.checked_add(line_offset))
            .and_then(|line| line.checked_add(1))
            .and_then(|line| u32::try_from(line).ok())
            .ok_or("a line is out of range")?;
        let column = column
            .checked_add(1)
            .and_then(|column| u32::try_from(column).ok())
            .ok_or("a column is out of range")?;
        Ok((line, column))
    }
}

fn function_proof(
    reader: &Reader<'_>,
    shared: Object,
    script: Object,
) -> Result<FunctionProof, Problem> {
    Ok(FunctionProof {
        script: script.0,
        script_proof: ScriptProof {
            id: reader.smi_field(script, Field::ScriptId)?,
            source: reader.field(script, Field::ScriptSource)?,
        },
        literal: reader.int32_field(shared, Field::SharedFunctionInfoFunctionLiteralId)?,
    })
}

const SCAN: u64 = 1 << 16;

const ENDS_READ: usize = 512;

const MAX_LINE_ENDS: usize = 1 << 22;
const MAX_SOURCE_SCAN: u64 = 1 << 24;

impl Lines {
    fn cover(
        &mut self,
        reader: &Reader<'_>,
        script: Object,
        offset: u64,
        mut shared: Option<&mut Source>,
    ) -> Result<(), Problem> {
        let word = reader.field(script, Field::ScriptLineEnds)?;
        let computed = reader
            .object(word)?
            .filter(|ends| reader.is(*ends, Constant::FixedArrayType).unwrap_or(false));
        if computed.map(|ends| ends.0) != self.ends_word {
            *self = Self {
                ends_word: computed.map(|ends| ends.0),
                ..Self::default()
            };
        }
        if self.complete || self.ends.last().is_some_and(|end| *end >= offset) {
            return Ok(());
        }

        if let Some(ends) = computed {
            let count = u64::try_from(reader.smi_field(ends, Field::FixedArrayBaseLength)?)
                .map_err(|_| "a script's line ends have a negative length")?;
            if count > MAX_LINE_ENDS as u64 {
                return Err("a script exceeds the line ends limit".into());
            }
            let first = reader.field_address(ends, Field::FixedArrayObjects)?;
            let mut index = self.ends.len() as u64;
            let mut words = [0_u8; 8 * ENDS_READ];
            while index < count {
                let batch = usize::try_from((count - index).min(ENDS_READ as u64)).unwrap_or(0);
                let words = words
                    .get_mut(..8 * batch)
                    .ok_or("a batch of line ends is larger than its buffer")?;
                reader.bytes_into(address_at(first, index * 8)?, words)?;
                for word in words.as_chunks::<8>().0 {
                    let end = reader
                        .smi(u64::from_le_bytes(*word))?
                        .and_then(|end| u64::try_from(end).ok())
                        .ok_or("a script's line end is not an offset")?;
                    self.ends.push(end);
                    index += 1;
                    if end >= offset {
                        return Ok(());
                    }
                }
            }
            self.complete = true;
            return Ok(());
        }

        let source = reader
            .object(reader.field(script, Field::ScriptSource)?)?
            .ok_or("the script keeps no source and no line ends")?;
        let length = u64::try_from(reader.int32_field(source, Field::StringLength)?)
            .map_err(|_| "a script's source has a negative length")?;
        let target = offset.saturating_add(1).min(length);
        if target > MAX_SOURCE_SCAN {
            return Err("the script's offset exceeds the source scan limit".into());
        }
        let mut text = Vec::new();
        while self.scanned < target {
            let limit = (length - self.scanned).min(SCAN);
            text.clear();
            reader.string_into(source, self.scanned, limit + 1, 0, &mut text)?;
            let scanned = self.scanned;
            let consumed = text.len().min(limit as usize);
            if consumed == 0 {
                return Err("the script's source ends before its declared length".into());
            }

            let read = self.same;
            let hash = twox_hash::XxHash3_128::oneshot(zerocopy::IntoBytes::as_bytes(&text[..]));
            if let Some(shared) = shared.as_deref_mut()
                && shared.reads.is_empty()
            {
                shared.length = length;
            }
            let shared = shared
                .as_deref_mut()
                .filter(|shared| shared.length == length && scanned == read as u64 * SCAN);
            let ends = match shared {
                Some(shared) if shared.reads.get(read) == Some(&hash) => {
                    self.same += 1;
                    shared.read_ends(read).to_vec()
                }
                shared => {
                    let ends = scan(&text, consumed, scanned, self.ends.last().copied());
                    if let Some(shared) = shared.filter(|shared| shared.reads.len() == read) {
                        shared.reads.push(hash);
                        shared.ends.extend_from_slice(&ends);
                        shared.found.push(shared.ends.len());
                        self.same += 1;
                        debug_assert_eq!(self.same, shared.reads.len(), "reads matched");
                    }
                    ends
                }
            };

            if ends.len() > MAX_LINE_ENDS - self.ends.len() {
                return Err("a script exceeds the line ends limit".into());
            }
            self.ends.extend(ends);
            self.scanned += consumed as u64;
        }
        self.complete = self.scanned >= length;
        Ok(())
    }
}

fn scan(text: &[u16], consumed: usize, scanned: u64, last: Option<u64>) -> Vec<u64> {
    let mut ends = Vec::new();
    for (at, &unit) in text.iter().take(consumed).enumerate() {
        let end = scanned + at as u64;
        match unit {
            0x0d => ends.push(end + u64::from(text.get(at + 1) == Some(&0x0a))),
            0x0a if ends.last().copied().or(last) != Some(end) => ends.push(end),
            0x2028 | 0x2029 => ends.push(end),
            _ => {}
        }
    }
    ends
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::super::objects::{Object, Problem, Reader};
    use super::Table;
    use crate::layout::{Constant, Field, V8Layout, V8Version};
    use microscope_runtimes::runtime_model::MemoryStop;

    type Heap = MemoryStop;

    fn layout() -> V8Layout {
        let mut layout = crate::extract::generated_layout(14, 6).expect("a layout");
        for (constant, value) in [
            (Constant::SmiTag, 0),
            (Constant::SmiTagMask, 1),
            (Constant::SmiShiftSize, 31),
            (Constant::HeapObjectTag, 1),
            (Constant::HeapObjectTagMask, 3),
            (Constant::StringRepresentationMask, 7),
            (Constant::SeqStringTag, 0),
            (Constant::ExternalStringTag, 2),
            (Constant::StringEncodingMask, 8),
            (Constant::OneByteStringTag, 8),
            (Constant::FirstNonstringType, 128),
        ] {
            layout.set_constant(constant, value);
        }
        layout
    }

    fn reader<'a>(heap: &'a Heap, layout: &'a V8Layout) -> Reader<'a> {
        Reader {
            stop: heap,
            layout,
            version: V8Version {
                major: 14,
                minor: 6,
                ..V8Version::default()
            },
            charge: None,
            blocks: None,
        }
    }

    const fn smi(value: u64) -> u64 {
        value << 32
    }

    struct Writer<'a> {
        heap: &'a mut Heap,
        layout: &'a V8Layout,
    }

    impl Writer<'_> {
        fn offset(&self, field: Field) -> u64 {
            self.layout.field(field).expect("a field")
        }

        fn map(&mut self, at: u64, ty: u16) -> u64 {
            let instance_type = self.offset(Field::MapInstanceType);
            self.heap.word(at, at + 1);
            self.heap.bytes(at + instance_type, &ty.to_le_bytes());
            at + 1
        }

        fn field(&mut self, object: u64, field: Field, word: u64) {
            let at = object - 1 + self.offset(field);
            self.heap.word(at, word);
        }

        fn string(&mut self, at: u64, map: u64, text: &str) -> u64 {
            let length = u32::try_from(text.len()).expect("a short string");
            self.heap.word(at, map);
            let length_at = at + self.offset(Field::StringLength);
            self.heap.bytes(length_at, &length.to_le_bytes());
            let chars = at + self.offset(Field::SeqOneByteStringChars);
            self.heap.bytes(chars, text.as_bytes());
            at + 1
        }

        fn string_units(&mut self, at: u64, map: u64, text: &[u16]) -> u64 {
            self.heap.word(at, map);
            let length_at = at + self.offset(Field::StringLength);
            self.heap
                .bytes(length_at, &u32::try_from(text.len()).unwrap().to_le_bytes());
            let chars = at + self.offset(Field::SeqTwoByteStringChars);
            for (index, unit) in text.iter().enumerate() {
                self.heap
                    .bytes(chars + index as u64 * 2, &unit.to_le_bytes());
            }
            at + 1
        }

        fn script(&mut self, at: u64, map: u64, (id, name, source): (u64, u64, u64)) -> u64 {
            let script = at + 1;
            self.heap.word(at, map);
            self.field(script, Field::ScriptId, smi(id));
            self.field(script, Field::ScriptName, name);
            self.field(script, Field::ScriptSourceUrl, smi(0));
            self.field(script, Field::ScriptSource, source);
            self.field(script, Field::ScriptLineEnds, smi(0));
            self.field(script, Field::ScriptLineOffset, smi(0));
            self.field(script, Field::ScriptColumnOffset, smi(0));
            script
        }
    }

    #[test]
    fn source_scanning_coalesces_crlf_at_a_read_boundary() {
        let layout = layout();
        let mut heap = Heap::default();
        let mut writer = Writer {
            heap: &mut heap,
            layout: &layout,
        };
        let map = writer.map(0x1000, 0);
        let scan = u32::try_from(super::SCAN).unwrap();
        let mut text = vec![u16::from(b'a'); usize::try_from(scan).unwrap() - 1];
        text.extend("\r\nb".encode_utf16());
        let source = writer.string_units(0x10000, map, &text);
        let name = writer.string_units(0x2000, map, &['s' as u16]);
        let script = Object(writer.script(0x3000, 0, (1, name, source)));
        let mut table = Table::default();
        let reader = reader(&heap, &layout);
        assert_eq!(
            table.line_column(&reader, script, super::SCAN - 1).unwrap(),
            (1, scan)
        );
        assert_eq!(
            table.line_column(&reader, script, super::SCAN).unwrap(),
            (1, scan + 1)
        );
        assert_eq!(
            table.line_column(&reader, script, super::SCAN + 1).unwrap(),
            (2, 1)
        );
    }

    #[test]
    fn oversized_line_end_arrays_report_a_limit_instead_of_a_prefix() {
        let layout = layout();
        let mut heap = Heap::default();
        let mut writer = Writer {
            heap: &mut heap,
            layout: &layout,
        };
        let ty = u16::try_from(layout.constant(Constant::FixedArrayType).unwrap()).unwrap();
        let map = writer.map(0x1000, ty);
        let script = Object(writer.script(0x2000, 0, (1, 0, 0)));
        let ends = 0x3001;
        writer.heap.word(0x3000, map);
        writer.field(ends, Field::FixedArrayBaseLength, smi((1 << 22) + 1));
        writer.field(ends, Field::FixedArrayObjects, smi(0));
        writer.field(script.0, Field::ScriptLineEnds, ends);
        let mut lines = super::Lines::default();
        let problem = lines
            .cover(&reader(&heap, &layout), script, 0, None)
            .expect_err("the declared line count exceeds the limit");
        assert!(problem.contains("limit"), "{problem}");
    }

    #[test]
    fn source_scanning_refuses_offsets_beyond_its_total_work_limit() {
        let layout = layout();
        let mut heap = Heap::default();
        let mut writer = Writer {
            heap: &mut heap,
            layout: &layout,
        };
        let map = writer.map(0x1000, 8);
        let source = writer.string(0x2000, map, "");
        let length_at = 0x2000 + writer.offset(Field::StringLength);
        writer
            .heap
            .bytes(length_at, &((1_i32 << 24) + 1).to_le_bytes());
        let script = Object(writer.script(0x3000, 0, (1, 0, source)));
        let mut lines = super::Lines::default();
        let problem = lines
            .cover(&reader(&heap, &layout), script, 1 << 24, None)
            .expect_err("the source scan is bounded");
        assert!(problem.contains("scan limit"), "{problem}");
    }

    #[test]
    fn identity_strings_report_their_limit_instead_of_truncating() {
        let layout = layout();
        let mut heap = Heap::default();
        let mut writer = Writer {
            heap: &mut heap,
            layout: &layout,
        };
        let map = writer.map(0x1000, 8);
        let text = "x".repeat(usize::try_from(super::super::objects::MAX_STRING).unwrap());
        let string = Object(writer.string(0x10000, map, &text));
        assert_eq!(reader(&heap, &layout).string(string).unwrap(), text);
        let mut writer = Writer {
            heap: &mut heap,
            layout: &layout,
        };
        writer.string(0x10000, map, &(text + "x"));
        let problem = reader(&heap, &layout)
            .string(string)
            .expect_err("the string exceeds the limit");
        assert!(problem.contains("limit"), "{problem}");
    }

    #[test]
    fn uncached_external_strings_do_not_read_the_adjacent_word_as_data() {
        let layout = layout();
        let mut heap = Heap::default();
        let mut writer = Writer {
            heap: &mut heap,
            layout: &layout,
        };
        let cached = writer.map(0x1000, 8 | 2);
        let uncached = writer.map(0x1100, 8 | 2 | 16);
        writer.heap.word(0x2000, cached);
        writer.heap.bytes(
            0x2000 + writer.offset(Field::StringLength),
            &3_i32.to_le_bytes(),
        );
        writer.field(0x2001, Field::ExternalStringResourceData, 0x3000);
        writer.heap.bytes(0x3000, b"bad");
        assert_eq!(
            reader(&heap, &layout).string(Object(0x2001)).unwrap(),
            "bad"
        );
        heap.word(0x2000, uncached);
        let problem = reader(&heap, &layout)
            .string(Object(0x2001))
            .expect_err("an uncached external string has no cached data field");
        assert!(problem.contains("uncached"), "{problem}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn corrupted_scripts_and_line_ends_stay_bounded_without_panicking(
            line_ends_word in prop_oneof![
                crate::test_strategies::hostile_address(vec![0x3001, 0x4001]),
                crate::test_strategies::u64_edges(),
            ],
            source_word in prop_oneof![
                crate::test_strategies::hostile_address(vec![0x2001, 0x3001]),
                crate::test_strategies::u64_edges(),
            ],
            ends_len in any::<u64>(),
            offset in crate::test_strategies::u64_edges(),
            read_limit in 1u64..32,
        ) {
            let layout = layout();
            let mut heap = Heap::default();
            let mut writer = Writer {
                heap: &mut heap,
                layout: &layout,
            };
            let ty = u16::try_from(layout.constant(Constant::FixedArrayType).unwrap()).unwrap();
            let arr_map = writer.map(0x1000, ty);
            let str_map = writer.map(0x1100, 0);
            let source = writer.string_units(0x2000, str_map, &[0xd800, u16::from(b'\n')]);
            let script = Object(writer.script(0x3000, 0, (1, source, source_word)));
            writer.heap.word(0x4000, arr_map);
            writer.field(0x4001, Field::FixedArrayBaseLength, ends_len);
            writer.field(script.0, Field::ScriptLineEnds, line_ends_word);

            let reads = std::cell::Cell::new(0u64);
            let charge = |_bytes: usize| -> Result<(), Problem> {
                let next = reads.get() + 1;
                if next > read_limit {
                    return Err("read budget exhausted".into());
                }
                reads.set(next);
                Ok(())
            };
            let mut r = reader(&heap, &layout);
            r.charge = Some(&charge);
            let mut table = Table::default();
            let _ = table.line_column(&r, script, offset);
            prop_assert!(reads.get() <= read_limit);
        }
    }

    mod deterministic_cache_tests {
        use super::super::super::objects::{Object, Reader};
        use super::super::Table;
        use crate::layout::{Constant, Field, V8Layout, V8Version};
        use microscope_core::{LoadBias, ThreadId, VirtualAddress};
        use microscope_runtimes::runtime_model::RuntimeStop;
        use std::collections::HashMap;
        #[derive(Default)]
        struct Heap(HashMap<u64, u8>);

        impl Heap {
            fn bytes(&mut self, address: u64, bytes: &[u8]) {
                for (at, byte) in (address..).zip(bytes) {
                    self.0.insert(at, *byte);
                }
            }

            fn word(&mut self, address: u64, word: u64) {
                self.bytes(address, &word.to_le_bytes());
            }
        }

        impl RuntimeStop for Heap {
            fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool {
                for (at, byte) in (address.get()..).zip(bytes.iter_mut()) {
                    let Some(read) = self.0.get(&at) else {
                        return false;
                    };
                    *byte = *read;
                }
                true
            }

            fn thread_pointer(&self, _thread: ThreadId) -> Option<u64> {
                None
            }

            fn instruction(&self, _thread: ThreadId) -> Option<VirtualAddress> {
                None
            }

            fn load_bias(&self) -> LoadBias {
                LoadBias::default()
            }

            fn threads(&self) -> Vec<ThreadId> {
                Vec::new()
            }
        }

        fn layout() -> V8Layout {
            let mut layout = crate::extract::generated_layout(14, 6).expect("a layout");
            for (constant, value) in [
                (Constant::SmiTag, 0),
                (Constant::SmiTagMask, 1),
                (Constant::SmiShiftSize, 31),
                (Constant::HeapObjectTag, 1),
                (Constant::HeapObjectTagMask, 3),
                (Constant::StringRepresentationMask, 7),
                (Constant::SeqStringTag, 0),
                (Constant::ExternalStringTag, 2),
                (Constant::StringEncodingMask, 8),
                (Constant::OneByteStringTag, 8),
                (Constant::FirstNonstringType, 128),
            ] {
                layout.set_constant(constant, value);
            }
            layout
        }

        fn reader<'a>(heap: &'a Heap, layout: &'a V8Layout) -> Reader<'a> {
            Reader {
                stop: heap,
                layout,
                version: V8Version {
                    major: 14,
                    minor: 6,
                    ..V8Version::default()
                },
                charge: None,
                blocks: None,
            }
        }

        const fn smi(value: u64) -> u64 {
            value << 32
        }

        struct Writer<'a> {
            heap: &'a mut Heap,
            layout: &'a V8Layout,
        }

        impl Writer<'_> {
            fn offset(&self, field: Field) -> u64 {
                self.layout.field(field).expect("a field")
            }

            fn map(&mut self, at: u64, ty: u16) -> u64 {
                let instance_type = self.offset(Field::MapInstanceType);
                self.heap.word(at, at + 1);
                self.heap.bytes(at + instance_type, &ty.to_le_bytes());
                at + 1
            }

            fn field(&mut self, object: u64, field: Field, word: u64) {
                let at = object - 1 + self.offset(field);
                self.heap.word(at, word);
            }

            fn string(&mut self, at: u64, map: u64, text: &str) -> u64 {
                let length = u32::try_from(text.len()).expect("a short string");
                self.heap.word(at, map);
                let length_at = at + self.offset(Field::StringLength);
                self.heap.bytes(length_at, &length.to_le_bytes());
                let chars = at + self.offset(Field::SeqOneByteStringChars);
                self.heap.bytes(chars, text.as_bytes());
                at + 1
            }

            fn string_units(&mut self, at: u64, map: u64, text: &[u16]) -> u64 {
                self.heap.word(at, map);
                let length_at = at + self.offset(Field::StringLength);
                self.heap
                    .bytes(length_at, &u32::try_from(text.len()).unwrap().to_le_bytes());
                let chars = at + self.offset(Field::SeqTwoByteStringChars);
                for (index, unit) in text.iter().enumerate() {
                    self.heap
                        .bytes(chars + index as u64 * 2, &unit.to_le_bytes());
                }
                at + 1
            }

            fn script(&mut self, at: u64, map: u64, (id, name, source): (u64, u64, u64)) -> u64 {
                let script = at + 1;
                self.heap.word(at, map);
                self.field(script, Field::ScriptId, smi(id));
                self.field(script, Field::ScriptName, name);
                self.field(script, Field::ScriptSourceUrl, smi(0));
                self.field(script, Field::ScriptSource, source);
                self.field(script, Field::ScriptLineEnds, smi(0));
                self.field(script, Field::ScriptLineOffset, smi(0));
                self.field(script, Field::ScriptColumnOffset, smi(0));
                script
            }

            fn shared(&mut self, at: u64, map: u64, script: u64, literal: u32, name: u64) -> u64 {
                let shared = at + 1;
                self.heap.word(at, map);
                self.field(shared, Field::SharedFunctionInfoScript, script);
                self.field(shared, Field::SharedFunctionInfoNameOrScopeInfo, name);
                let literal_at = at + self.offset(Field::SharedFunctionInfoFunctionLiteralId);
                self.heap.bytes(literal_at, &literal.to_le_bytes());
                shared
            }
        }

        #[test]
        fn source_scanning_counts_every_javascript_line_terminator() {
            let layout = layout();
            for separator in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
                let mut heap = Heap::default();
                let mut writer = Writer {
                    heap: &mut heap,
                    layout: &layout,
                };
                let string_map = writer.map(0x1000, 0);
                let source: Vec<_> = format!("a{separator}b").encode_utf16().collect();
                let source = writer.string_units(0x2000, string_map, &source);
                let name = writer.string_units(0x2100, string_map, &['s' as u16]);
                let script = writer.script(0x3000, 0, (1, name, source));
                let mut table = Table::default();
                let reader = reader(&heap, &layout);
                let at = 1 + separator.encode_utf16().count() as u64;
                assert_eq!(
                    table.line_column(&reader, Object(script), at).unwrap(),
                    (2, 1),
                    "{separator:?}"
                );
                assert_eq!(
                    table.line_column(&reader, Object(script), 1).unwrap(),
                    (1, 2),
                    "{separator:?}"
                );
            }
        }

        #[test]
        fn scripts_of_one_path_share_line_ends_only_where_their_sources_match() {
            let layout = layout();
            let mut heap = Heap::default();
            let mut writer = Writer {
                heap: &mut heap,
                layout: &layout,
            };
            let map = writer.map(0x1000, 0);
            let scan = usize::try_from(super::super::SCAN).unwrap();
            let first: String = "a".repeat(scan - 1) + "\n";
            let name = writer.string_units(0x2000, map, &['s' as u16]);
            let mut script = |at: u64, rest: &str| {
                let text: Vec<u16> = format!("{first}{rest}").encode_utf16().collect();
                let source = writer.string_units(at << 20, map, &text);
                Object(writer.script(0x3000 + at * 0x100, 0, (at, name, source)))
            };
            let (worker, other, again) = (script(1, "b\nc"), script(2, "bc\n"), script(3, "b\nc"));
            let mut table = Table::default();
            let reader = reader(&heap, &layout);
            let at = super::super::SCAN + 2;

            assert_eq!(table.line_column(&reader, worker, at).unwrap(), (3, 1));
            assert_eq!(table.line_column(&reader, other, at).unwrap(), (2, 3));
            assert_eq!(table.line_column(&reader, again, at).unwrap(), (3, 1));
            let row = |script: Object| &table.scripts[&script.0].lines;
            assert_eq!(
                (row(worker).same, row(other).same, row(again).same),
                (2, 1, 2)
            );
            assert_eq!(table.sources["s"].reads.len(), 2);
        }

        #[test]
        fn function_rows_miss_when_the_script_source_changes_without_its_id() {
            let layout = layout();
            let mut heap = Heap::default();
            let mut writer = Writer {
                heap: &mut heap,
                layout: &layout,
            };
            let string_map = writer.map(0x1000, 8);
            let script_map = writer.map(
                0x1100,
                u16::try_from(layout.constant(Constant::ScriptType).unwrap()).unwrap(),
            );
            let first = writer.string(0x2000, string_map, "first");
            let second = writer.string(0x2100, string_map, "second");
            let source_a = writer.string(0x2200, string_map, "a");
            let source_b = writer.string(0x2300, string_map, "b");
            let script = writer.script(0x3000, script_map, (7, first, source_a));
            let shared = Object(writer.shared(0x4000, 0, script, 1, first));
            let mut table = Table::default();
            assert_eq!(
                &*table
                    .function_name(&reader(&heap, &layout), shared)
                    .unwrap(),
                "first"
            );
            let mut writer = Writer {
                heap: &mut heap,
                layout: &layout,
            };
            writer.script(0x3000, script_map, (7, second, source_b));
            writer.shared(0x4000, 0, script, 1, second);
            assert_eq!(
                &*table
                    .function_name(&reader(&heap, &layout), shared)
                    .unwrap(),
                "second"
            );
        }

        #[test]
        fn a_row_misses_when_another_object_takes_its_address() {
            let layout = layout();
            let ty =
                |constant| u16::try_from(layout.constant(constant).expect("a type")).expect("u16");
            let mut heap = Heap::default();
            let mut writer = Writer {
                heap: &mut heap,
                layout: &layout,
            };
            let string_map = writer.map(0x1000, 8);
            let script_map = writer.map(0x1100, ty(Constant::ScriptType));
            let shared_map = writer.map(0x1200, ty(Constant::SharedFunctionInfoType));
            let first = writer.string(0x2000, string_map, "first");
            let second = writer.string(0x2100, string_map, "second");
            let a = writer.string(0x2200, string_map, "/a.js");
            let b = writer.string(0x2300, string_map, "/b.js");
            let a_source = writer.string(0x3000, string_map, "x\nyy\nzzz\n");
            let b_source = writer.string(0x3100, string_map, "one line, then\nanother");
            let script = writer.script(0x4000, script_map, (7, a, a_source));
            let shared = writer.shared(0x5000, shared_map, script, 1, first);

            let version = V8Version {
                major: 14,
                minor: 6,
                ..V8Version::default()
            };
            let mut table = Table::default();
            let read = |heap: &Heap, table: &mut Table| {
                let reader = Reader {
                    stop: heap,
                    layout: &layout,
                    version,
                    charge: None,
                    blocks: None,
                };
                let (script, shared) = (Object(script), Object(shared));
                (
                    table
                        .function_name(&reader, shared)
                        .expect("a name")
                        .to_string(),
                    table.path(&reader, script).expect("a path").to_string(),
                    table.line_column(&reader, script, 6).expect("a line"),
                    table.line_column(&reader, script, 1).expect("a line"),
                )
            };
            let expected =
                |name: &str, path: &str, far, near| (name.to_owned(), path.to_owned(), far, near);
            assert_eq!(
                read(&heap, &mut table),
                expected("first", "/a.js", (3, 2), (1, 2))
            );

            let mut writer = Writer {
                heap: &mut heap,
                layout: &layout,
            };
            writer.shared(0x5000, shared_map, script, 2, second);
            assert_eq!(
                read(&heap, &mut table),
                expected("second", "/a.js", (3, 2), (1, 2))
            );

            let mut writer = Writer {
                heap: &mut heap,
                layout: &layout,
            };
            writer.script(0x4000, script_map, (8, b, b_source));
            assert_eq!(
                read(&heap, &mut table),
                expected("second", "/b.js", (1, 7), (1, 2))
            );
        }
    }
}
