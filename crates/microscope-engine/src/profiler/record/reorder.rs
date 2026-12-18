use rayon::prelude::*;
use std::sync::Arc;

use foldhash::HashMap;

use super::super::interpreted::{self};
use super::held::{Batches, RecordAt};
use crate::capture::records::AccountKind;
use crate::profiler::perf_decode as decode;
use crate::profiler::perf_types as perf;

use crate::model::{Pid, Tid};
use crate::unwind::sample::FrameRules;

use super::state::{Loads, Ordered, PARALLEL_UNWIND_THRESHOLD, Pairs, PreUnwound};
use super::{Processor, Unpaired, code_at, record_at, span_with, unwind_with_modules};

impl Processor {
    pub fn ingest(&mut self, batch: &[u8], watermark: Option<u64>) {
        let mut batches = std::mem::take(&mut self.reorder.batches);
        let added = batches.copy(batch);
        let blocks = span_with(self.reorder.loading_blocks.take(), &added);
        self.ingest_blocks(batches, blocks, watermark);
    }

    pub fn ingest_drained(
        &mut self,
        drain: impl FnOnce(&mut perf::Blocks),
        watermark: Option<u64>,
    ) {
        let mut batches = std::mem::take(&mut self.reorder.batches);
        let added = batches.fill(drain);
        let blocks = span_with(self.reorder.loading_blocks.take(), &added);
        self.ingest_blocks(batches, blocks, watermark);
    }

    /// Drains perf ring blocks incrementally while a stopped image parses DWARF.
    ///
    /// Resolves new `Mmap` layouts and live Python/V8 heap frames in `O(new)` time
    /// without re-scanning `self.reorder.held`.
    pub fn drain_while_loading(&mut self, drain: impl FnOnce(&mut perf::Blocks)) {
        let mut batches = std::mem::take(&mut self.reorder.batches);
        let blocks = batches.fill(drain);
        if blocks.is_empty() {
            self.reorder.batches = batches;
            return;
        }
        self.reorder.loading_blocks = Some(span_with(self.reorder.loading_blocks.take(), &blocks));
        let Some(outputs) = self.probes.interpreted.as_ref().map(|i| i.outputs.clone()) else {
            self.reorder.batches = batches;
            return;
        };
        for block in blocks.clone() {
            let mut offset = 0;
            while let Some(bytes) = batches.bytes(block).get(offset..)
                && !bytes.is_empty()
            {
                let Some(Ok((record, length))) = decode::next_with_options(
                    bytes,
                    &outputs,
                    &self.sink.raw_ids,
                    self.sink.fixed_period,
                ) else {
                    break;
                };
                offset += length;
                if let decode::Record::Mmap(mmap) = record {
                    self.mapped_early(&mmap);
                }
            }
        }
        for block in blocks {
            let mut offset = 0;
            while let Some(bytes) = batches.bytes(block).get(offset..)
                && !bytes.is_empty()
            {
                let Some(Ok((record, length))) = decode::next_with_options(
                    bytes,
                    &outputs,
                    &self.sink.raw_ids,
                    self.sink.fixed_period,
                ) else {
                    break;
                };
                offset += length;
                let time = record.time().unwrap_or(self.reorder.latest);
                if let decode::Record::Output {
                    pid,
                    tid,
                    cpu,
                    data,
                    ..
                } = record
                {
                    let (processes, images) = (&self.modules.processes, &self.modules.images);
                    if let Some(interpreted) = self.probes.interpreted.as_mut() {
                        let code = |address| code_at(processes, images, pid, address);
                        interpreted.drained(pid, (tid, cpu, time), data, &code);
                    }
                }
            }
        }
        self.reorder.batches = batches;
    }

    pub fn ingest_drained_after_probes(
        &mut self,
        drain: impl FnOnce(&mut perf::Blocks),
        watermark: u64,
    ) {
        self.reorder.loads = Loads::AfterProbes;
        self.ingest_drained(drain, Some(watermark));
        self.reorder.loads = Loads::AsMapped;
    }

    pub(super) fn ingest_blocks(
        &mut self,
        batches: Batches,
        blocks: std::ops::Range<u64>,
        watermark: Option<u64>,
    ) {
        let began = self.own_cpu();
        self.process_blocks(batches, blocks, watermark);
        self.stats.ingesting += self.own_cpu().saturating_sub(began);
    }

    fn record_output_event(
        &mut self,
        unpaired: &mut Unpaired,
        deferred_outputs: &mut Vec<(Pid, interpreted::RecordKey, usize)>,
        pid: Pid,
        key: interpreted::RecordKey,
        data: &[u8],
        index: usize,
    ) {
        let had_runtime = self
            .probes
            .interpreted
            .as_ref()
            .is_some_and(|interpreted| interpreted.has_runtime(pid));
        self.output_drained(unpaired, pid, key, data);
        if !had_runtime {
            deferred_outputs.push((pid, key, index));
        }
        unpaired.push(((key.0, key.1), key.2, index));
    }

    pub(super) fn process_blocks(
        &mut self,
        batches: Batches,
        blocks: std::ops::Range<u64>,
        watermark: Option<u64>,
    ) {
        self.reorder.stopped = None;
        let outputs = self.begin_batch_outputs();

        let (mut records, mut order) = (
            std::mem::take(&mut self.reorder.records),
            std::mem::take(&mut self.reorder.order),
        );
        records.clear();
        records.append(&mut self.reorder.held);
        let held = records.len();
        order.clear();

        let (mut unpaired, mut pairs): (Unpaired, Pairs) = (Vec::new(), HashMap::default());
        let mut paired_outputs = std::collections::BTreeSet::new();
        let mut mappings = Vec::new();
        let mut deferred_outputs: Vec<(Pid, interpreted::RecordKey, usize)> = Vec::new();
        let (mut next_held, mut block, mut offset) = (0, blocks.start, 0);

        loop {
            let bytes = match records.get(next_held).filter(|_| next_held < held) {
                Some(&at) => batches.record(at),
                None if block < blocks.end => {
                    batches.bytes(block).get(offset..).unwrap_or_default()
                }
                None => break,
            };
            let next = decode::next_with_options(
                bytes,
                &outputs,
                &self.sink.raw_ids,
                self.sink.fixed_period,
            );
            let Some(Ok((record, length))) = next else {
                if next.is_some() {
                    self.sink.builder.count(AccountKind::Malformed as u32, 1);
                }
                if next_held < held {
                    next_held += 1;
                } else {
                    (block, offset) = (block + 1, 0);
                }
                continue;
            };
            let index = if next_held < held {
                next_held += 1;
                next_held - 1
            } else {
                records.push(RecordAt::new(block, offset, length));
                offset += length;
                records.len() - 1
            };

            let time = record.time().unwrap_or(self.reorder.latest);
            match record {
                decode::Record::Output {
                    pid,
                    tid,
                    cpu,
                    data,
                    ..
                } => {
                    self.record_output_event(
                        &mut unpaired,
                        &mut deferred_outputs,
                        pid,
                        (tid, cpu, time),
                        data,
                        index,
                    );
                    continue;
                }
                decode::Record::Sample(sample) => {
                    let key = (sample.tid, sample.cpu);
                    if let Some(at) = unpaired.iter().position(|(of, ..)| *of == key) {
                        let (_, time, pair) = unpaired.swap_remove(at);
                        paired_outputs.insert(pair);
                        pairs.insert(index, ((key.0, key.1, time), pair));
                    }
                }
                decode::Record::Mmap(mmap) => {
                    self.mapped_early(&mmap);
                    mappings.push((time, index));
                }
                decode::Record::Comm { exec: true, .. } => mappings.push((time, index)),
                _ => {}
            }

            order.push((time, index));
        }

        self.replay_deferred_outputs(
            &deferred_outputs,
            &paired_outputs,
            &unpaired,
            &records,
            &batches,
            &outputs,
        );

        order.sort_unstable();
        if self.reorder.loads == Loads::AfterProbes {
            mappings.sort_unstable();
            self.find_probes_ahead(&mappings, &records, &batches, watermark);
        }
        let ordered = (order.as_slice(), records.as_slice(), &pairs);
        let watermark = self.process_ordered(ordered, &batches, &outputs, watermark);
        self.finish_processed_blocks(batches, records, order, unpaired, watermark);
    }

    pub(super) fn begin_batch_outputs(&mut self) -> Vec<u64> {
        self.probes
            .interpreted
            .as_mut()
            .map(|interpreted| {
                interpreted.batch();
                interpreted.outputs.clone()
            })
            .unwrap_or_default()
    }

    pub(super) fn finish_processed_blocks(
        &mut self,
        mut batches: Batches,
        records: Vec<RecordAt>,
        order: Vec<(u64, usize)>,
        unpaired: Unpaired,
        watermark: Option<u64>,
    ) {
        self.reorder.processed_to = self.reorder.processed_to.max(watermark.unwrap_or(0));
        self.hold_unpaired(unpaired, &records, watermark);
        self.recycle_paired();
        batches.release(&mut self.reorder.held);
        self.reorder.batches = batches;
        self.reorder.records = records;
        self.reorder.order = order;
        self.account_before(watermark.unwrap_or(u64::MAX));
        self.stats.processed = watermark
            .unwrap_or(self.reorder.latest)
            .max(self.stats.processed);
        self.map_lost_before(watermark.unwrap_or(u64::MAX));
    }

    pub(super) fn replay_deferred_outputs(
        &mut self,
        deferred_outputs: &[(Pid, interpreted::RecordKey, usize)],
        paired_outputs: &std::collections::BTreeSet<usize>,
        unpaired: &Unpaired,
        records: &[RecordAt],
        batches: &Batches,
        outputs: &[u64],
    ) {
        // Cross-CPU first batch: an `Output` on CPU 0 can precede the executable's `Mmap`
        // on CPU > 0 within the same drain; retry once all `mapped_early` records have run.
        for &(pid, key, index) in deferred_outputs {
            let still_live =
                paired_outputs.contains(&index) || unpaired.iter().any(|&(_, _, at)| at == index);
            if !still_live {
                continue;
            }
            let at = record_at(records, index);
            if let Some(Ok((decode::Record::Output { data, .. }, _))) =
                decode::next_of(batches.record(at), outputs)
            {
                let (processes, images) = (&self.modules.processes, &self.modules.images);
                if let Some(interpreted) = self.probes.interpreted.as_mut() {
                    let code = |address| code_at(processes, images, pid, address);
                    interpreted.drained(pid, key, data, &code);
                }
            }
        }
    }

    pub(super) fn process_ordered(
        &mut self,
        (order, records, pairs): Ordered<'_>,
        batches: &Batches,
        outputs: &[u64],
        watermark: Option<u64>,
    ) -> Option<u64> {
        let record = |index| record_at(records, index);
        let mut stopped = None;
        let mut pos = 0;
        while let Some(&(time, index)) = order.get(pos) {
            let at = record(index);
            let pair = pairs.get(&index).map(|&(key, pair)| (key, record(pair)));
            if stopped.is_some() || watermark.is_some_and(|watermark| time > watermark) {
                self.reorder.held.extend(pair.map(|(_, pair)| pair));
                self.reorder.held.push(at);
                pos += 1;
                continue;
            }

            // Detect a contiguous run of `Sample` records up to `watermark`
            // so their DWARF stack unwinds can run in parallel across the
            // worker pool while module mappings stay immutable.
            if self.sink.repeats.is_none()
                && let Some(run_end) =
                    self.sample_run_end(order, pos, records, batches, outputs, watermark)
                && run_end - pos >= PARALLEL_UNWIND_THRESHOLD
                && let Some(run) = order.get(pos..run_end)
            {
                let mut preunwound = std::mem::take(&mut self.unwind.parallel_results);
                self.unwind_sample_run(run, records, batches, outputs, &mut preunwound);
                for (&(sample_time, sample_index), pre) in run.iter().zip(preunwound.iter_mut()) {
                    let pre = pre.take();
                    let sample_at = record(sample_index);
                    let sample_pair = pairs
                        .get(&sample_index)
                        .map(|&(key, pair)| (key, record(pair)));
                    if stopped.is_some() {
                        self.reorder.held.extend(sample_pair.map(|(_, pair)| pair));
                        self.reorder.held.push(sample_at);
                        continue;
                    }
                    self.probes.paired = sample_pair.and_then(|(key, pair)| {
                        let data = self.output_data(batches.record(pair), outputs)?;
                        Some((key, data))
                    });
                    if let Some(Ok((decode::Record::Sample(sample), _))) = decode::next_with_options(
                        batches.record(sample_at),
                        outputs,
                        &self.sink.raw_ids,
                        self.sink.fixed_period,
                    ) {
                        self.process_sample_record(sample, pre);
                    }
                    if self.reorder.stopped.is_some() {
                        self.reorder.held.extend(sample_pair.map(|(_, pair)| pair));
                        self.reorder.held.push(sample_at);
                        stopped = Some(sample_time);
                    }
                }
                self.unwind.parallel_results = preunwound;
                pos = run_end;
                continue;
            }

            self.probes.paired = pair.and_then(|(key, pair)| {
                let data = self.output_data(batches.record(pair), outputs)?;
                Some((key, data))
            });

            if let Some(Ok((record, _))) = decode::next_with_options(
                batches.record(at),
                outputs,
                &self.sink.raw_ids,
                self.sink.fixed_period,
            ) {
                self.process(record);
            }

            if self.reorder.stopped.is_some() {
                self.reorder.held.extend(pair.map(|(_, pair)| pair));
                self.reorder.held.push(at);
                stopped = Some(time);
            }
            pos += 1;
        }

        let Some(time) = stopped else {
            return watermark;
        };
        let before = time.saturating_sub(1);
        Some(watermark.map_or(before, |watermark| watermark.min(before)))
    }

    pub(super) fn sample_run_end(
        &self,
        order: &[(u64, usize)],
        start: usize,
        records: &[RecordAt],
        batches: &Batches,
        outputs: &[u64],
        watermark: Option<u64>,
    ) -> Option<usize> {
        let mut end = start;
        while let Some(&(time, index)) = order.get(end) {
            if watermark.is_some_and(|wm| time > wm) {
                break;
            }
            let at = record_at(records, index);
            match decode::next_with_options(
                batches.record(at),
                outputs,
                &self.sink.raw_ids,
                self.sink.fixed_period,
            ) {
                Some(Ok((decode::Record::Sample(_), _))) => end += 1,
                _ => break,
            }
        }
        (end > start).then_some(end)
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn unwind_sample_run(
        &mut self,
        run: &[(u64, usize)],
        records: &[RecordAt],
        batches: &Batches,
        outputs: &[u64],
        out: &mut Vec<Option<PreUnwound>>,
    ) {
        self.unwind.parallel_modules.clear();
        for &(_, index) in run {
            let at = record_at(records, index);
            if let Some(Ok((decode::Record::Sample(sample), _))) = decode::next_with_options(
                batches.record(at),
                outputs,
                &self.sink.raw_ids,
                self.sink.fixed_period,
            ) {
                if let Some(allowed) = &self.sink.exact_pids
                    && !allowed.contains(&sample.pid)
                {
                    continue;
                }
                if !self
                    .unwind
                    .parallel_modules
                    .iter()
                    .any(|(pid, _)| *pid == sample.pid)
                {
                    let index = self
                        .modules
                        .processes
                        .entry(sample.pid)
                        .or_default()
                        .mapped
                        .index(&self.modules.images);
                    self.unwind.parallel_modules.push((sample.pid, index));
                }
            }
        }

        let pid_modules = &self.unwind.parallel_modules;
        let raw_ids = self.sink.raw_ids.as_slice();
        let fixed_period = self.sink.fixed_period;
        let limit = self.unwind.limit;
        let stack_bytes = self.unwind.stack_bytes;
        let exact_pids = self.sink.exact_pids.as_ref();

        let unwind_one = |scratch: &mut (
            Vec<(crate::unwind::DwarfRegister, u64)>,
            Vec<u64>,
            FrameRules,
        ),
                          &(_, index): &(u64, usize)|
         -> Option<PreUnwound> {
            let at = record_at(records, index);
            let Some(Ok((decode::Record::Sample(sample), _))) =
                decode::next_with_options(batches.record(at), outputs, raw_ids, fixed_period)
            else {
                return None;
            };
            if let Some(allowed) = exact_pids
                && !allowed.contains(&sample.pid)
            {
                return None;
            }
            let modules = Arc::clone(&pid_modules.iter().find(|(pid, _)| *pid == sample.pid)?.1);
            let (registers, chain, rules) = scratch;
            registers.clear();
            let dwarf_regs: &[crate::unwind::DwarfRegister] =
                if sample.registers.len() == decode::AARCH64_DWARF_REGISTERS.len() {
                    decode::AARCH64_DWARF_REGISTERS.as_slice()
                } else {
                    decode::DWARF_REGISTERS.as_slice()
                };
            registers.extend(dwarf_regs.iter().copied().zip(sample.registers.iter()));
            chain.clear();
            chain.extend(sample.user_chain());
            let mut frames = Vec::new();
            let (end, leaf_unwind_address) = unwind_with_modules(
                &modules,
                rules,
                registers,
                chain,
                &sample,
                (limit, stack_bytes),
                &mut frames,
            );
            Some(PreUnwound {
                frames,
                end,
                leaf_unwind_address,
                modules,
            })
        };

        out.clear();
        let installed = crate::pool::install(|| {
            run.par_iter()
                .map_init(
                    || {
                        (
                            Vec::with_capacity(decode::DWARF_REGISTERS.len()),
                            Vec::new(),
                            FrameRules::default(),
                        )
                    },
                    unwind_one,
                )
                .collect_into_vec(out);
        });
        if installed.is_err() {
            let mut scratch = (
                Vec::with_capacity(decode::DWARF_REGISTERS.len()),
                Vec::new(),
                FrameRules::default(),
            );
            out.extend(run.iter().map(|item| unwind_one(&mut scratch, item)));
        }
    }

    pub(super) fn process_sample_record(
        &mut self,
        sample: decode::Sample<'_>,
        preunwound: Option<PreUnwound>,
    ) {
        if let Some(allowed) = &self.sink.exact_pids
            && !allowed.contains(&sample.pid)
        {
            return;
        }
        let time = sample.time;
        self.account_before(time);
        self.map_lost_before(time);
        if time < self.reorder.latest.max(self.reorder.processed_to) {
            self.sink.builder.count(AccountKind::LateRecords as u32, 1);
        }
        self.reorder.latest = self.reorder.latest.max(time);
        self.reorder.first = Some(self.reorder.first.map_or(time, |first| first.min(time)));
        self.sample_inner(&sample, preunwound);
    }

    pub(super) fn output_drained(
        &mut self,
        unpaired: &mut Unpaired,
        pid: Pid,
        (tid, cpu, time): (Tid, u32, u64),
        data: &[u8],
    ) {
        let (processes, images) = (&self.modules.processes, &self.modules.images);
        let Some(interpreted) = self.probes.interpreted.as_mut() else {
            return;
        };
        if let Some(index) = unpaired.iter().position(|(of, ..)| *of == (tid, cpu)) {
            let (_, superseded, _) = unpaired.remove(index);
            interpreted.dropped((tid, cpu, superseded));
        }

        let code = |address| code_at(processes, images, pid, address);
        interpreted.drained(pid, (tid, cpu, time), data, &code);
    }

    pub(super) fn output_data(&mut self, bytes: &[u8], outputs: &[u64]) -> Option<Vec<u8>> {
        let Some(Ok((decode::Record::Output { data, .. }, _))) = decode::next_of(bytes, outputs)
        else {
            return None;
        };
        let mut kept = std::mem::take(&mut self.probes.paired_bytes);
        kept.clear();
        kept.extend_from_slice(data);
        Some(kept)
    }

    pub(super) fn hold_unpaired(
        &mut self,
        unpaired: Unpaired,
        records: &[RecordAt],
        watermark: Option<u64>,
    ) {
        for ((tid, cpu), time, index) in unpaired {
            if watermark.is_some_and(|watermark| {
                time.saturating_add(interpreted::PAIRING_SLACK) > watermark
            }) {
                self.reorder.held.push(record_at(records, index));
            } else if let Some(interpreted) = &mut self.probes.interpreted {
                interpreted.dropped((tid, cpu, time));
            }
        }
    }
}
