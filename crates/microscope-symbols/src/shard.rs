//! Address-range shards of a `SymbolIndex`, so a reader decodes only the ranges its addresses
//! fall in rather than a whole binary's index.

use std::collections::BTreeMap;

use super::index::{
    InlineFrame, LineSpan, NO_INDEX, SymbolFunction, SymbolIndex, SymbolSpan, SymtabSpan,
};

/// An address interval in one of the index's sorted tables.
trait Span {
    fn start(&self) -> u64;
    fn end(&self) -> u64;
}

macro_rules! impl_span {
    ($($ty:ty),*) => {$(
        impl Span for $ty {
            fn start(&self) -> u64 {
                self.start
            }
            fn end(&self) -> u64 {
                self.end
            }
        }
    )*};
}
impl_span!(SymbolSpan, LineSpan, SymtabSpan);

/// The spans of a sorted, non-overlapping table that touch `[lo, hi)`.
fn touching<S: Span>(spans: &[S], lo: u64, hi: u64) -> &[S] {
    let first = spans.partition_point(|s| s.end() <= lo);
    let last = spans.partition_point(|s| s.start() < hi);
    spans.get(first..last.max(first)).unwrap_or_default()
}

impl SymbolIndex {
    /// Splits the index into shards of about `target_spans` spans each. Shard `i` covers
    /// addresses from its start up to the next shard's; the first starts at 0 and the last runs
    /// to the end of the address space. A shard answers `lookup_ref` for an address in its range
    /// exactly as the whole index does, and holds only the strings, files, functions and inlines
    /// its spans name, so it encodes and decodes on its own.
    #[must_use]
    pub fn shards(&self, target_spans: usize) -> Vec<(u64, Self)> {
        let starts = self.shard_starts(target_spans.max(1));
        let mut out = Vec::with_capacity(starts.len());
        for (i, &lo) in starts.iter().enumerate() {
            let hi = starts.get(i + 1).copied().unwrap_or(u64::MAX);
            out.push((lo, self.shard(lo, hi)));
        }

        debug_assert!(out.first().is_some_and(|(lo, _)| *lo == 0));
        debug_assert!(out.windows(2).all(|w| w[0].0 < w[1].0));
        out
    }

    /// Shard starts, taken every so many entries of the largest span table.
    fn shard_starts(&self, target_spans: usize) -> Vec<u64> {
        let lens = [
            self.spans.len(),
            self.line_spans.len(),
            self.symtab_spans.len(),
        ];
        let total: usize = lens.iter().sum();
        let largest = lens.iter().copied().max().unwrap_or(0);
        let mut starts = vec![0_u64];
        if total <= target_spans || largest == 0 {
            return starts;
        }

        // The largest table sets the pace; the others are spread over the same addresses.
        let step = (target_spans.saturating_mul(largest) / total).max(1);
        let start_at = |i: usize| -> u64 {
            if lens[1] == largest {
                self.line_spans[i].start
            } else if lens[0] == largest {
                self.spans[i].start
            } else {
                self.symtab_spans[i].start
            }
        };
        let mut i = step;
        while i < largest {
            let start = start_at(i);
            if starts.last().is_some_and(|&last| start > last) {
                starts.push(start);
            }
            i = i.saturating_add(step);
        }
        starts
    }

    fn shard(&self, lo: u64, hi: u64) -> Self {
        let mut b = ShardBuilder::new(self);

        let mut inline_runs: BTreeMap<(u32, u32), u32> = BTreeMap::new();
        let spans = touching(&self.spans, lo, hi)
            .iter()
            .map(|span| {
                let inline_start = *inline_runs
                    .entry((span.inline_start, span.inline_count))
                    .or_insert_with(|| b.inline_run(span.inline_start, span.inline_count));
                SymbolSpan {
                    inline_start,
                    ..*span
                }
            })
            .collect();
        let line_spans = touching(&self.line_spans, lo, hi)
            .iter()
            .map(|span| LineSpan {
                file: b.file(span.file),
                ..*span
            })
            .collect();
        let symtab_spans = touching(&self.symtab_spans, lo, hi)
            .iter()
            .map(|span| SymtabSpan {
                function: b.function(span.function),
                ..*span
            })
            .collect();

        let ShardBuilder {
            string_data,
            string_offsets,
            files,
            functions,
            inlines,
            ..
        } = b;
        Self {
            build_id: self.build_id.clone(),
            arch: self.arch.clone(),
            has_dwarf: self.has_dwarf,
            has_symtab: self.has_symtab,
            has_gopclntab: self.has_gopclntab,
            string_data,
            string_offsets,
            files,
            functions,
            inlines,
            spans,
            line_spans,
            symtab_spans,
        }
    }
}

/// Copies the rows a shard names out of the source index, renumbering them.
struct ShardBuilder<'a> {
    src: &'a SymbolIndex,
    string_data: String,
    string_offsets: Vec<u32>,
    string_ids: BTreeMap<u32, u32>,
    files: Vec<u32>,
    file_ids: BTreeMap<u32, u32>,
    functions: Vec<SymbolFunction>,
    function_ids: BTreeMap<u32, u32>,
    inlines: Vec<InlineFrame>,
}

impl<'a> ShardBuilder<'a> {
    fn new(src: &'a SymbolIndex) -> Self {
        Self {
            src,
            string_data: String::new(),
            string_offsets: vec![0],
            string_ids: BTreeMap::new(),
            files: Vec::new(),
            file_ids: BTreeMap::new(),
            functions: Vec::new(),
            function_ids: BTreeMap::new(),
            inlines: Vec::new(),
        }
    }

    fn string(&mut self, id: u32) -> u32 {
        if id == NO_INDEX {
            return NO_INDEX;
        }
        if let Some(&new) = self.string_ids.get(&id) {
            return new;
        }
        let Some(text) = self.src.string(id) else {
            return NO_INDEX;
        };
        let new = u32::try_from(self.string_offsets.len() - 1).unwrap_or(NO_INDEX);
        self.string_data.push_str(text);
        // A shard's strings are a subset of the source's, whose offsets fit in u32.
        self.string_offsets
            .push(u32::try_from(self.string_data.len()).unwrap_or(u32::MAX));
        self.string_ids.insert(id, new);
        new
    }

    fn file(&mut self, id: u32) -> u32 {
        if id == NO_INDEX {
            return NO_INDEX;
        }
        if let Some(&new) = self.file_ids.get(&id) {
            return new;
        }
        let Some(&str_id) = self.src.files.get(id as usize) else {
            return NO_INDEX;
        };
        let path = self.string(str_id);
        let new = u32::try_from(self.files.len()).unwrap_or(NO_INDEX);
        self.files.push(path);
        self.file_ids.insert(id, new);
        new
    }

    fn function(&mut self, id: u32) -> u32 {
        if id == NO_INDEX {
            return NO_INDEX;
        }
        if let Some(&new) = self.function_ids.get(&id) {
            return new;
        }
        let Some(func) = self.src.functions.get(id as usize) else {
            return NO_INDEX;
        };
        let (name, file, decl_line) = (func.name, func.file, func.decl_line);
        let function = SymbolFunction {
            name: self.string(name),
            file: self.file(file),
            decl_line,
        };
        let new = u32::try_from(self.functions.len()).unwrap_or(NO_INDEX);
        self.functions.push(function);
        self.function_ids.insert(id, new);
        new
    }

    /// Copies one span's inline chain, returning where it starts in the shard.
    fn inline_run(&mut self, start: u32, count: u32) -> u32 {
        let new_start = u32::try_from(self.inlines.len()).unwrap_or(NO_INDEX);
        let end = (start as usize).saturating_add(count as usize);
        let Some(run) = self.src.inlines.get(start as usize..end) else {
            return new_start;
        };
        for frame in run {
            let copied = InlineFrame {
                function: self.function(frame.function),
                call_file: self.file(frame.call_file),
                call_line: frame.call_line,
            };
            self.inlines.push(copied);
        }
        new_start
    }
}
