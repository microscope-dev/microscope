use rayon::prelude::*;
use std::sync::Arc;

use foldhash::HashMap;

use super::super::interpreted::{self};
use super::held::{Batches, RecordAt};
use crate::capture::records::AccountKind;
use crate::process_atlas::sampler_wire;
use crate::profiler::perf_decode as decode;
use crate::profiler::perf_types as perf;

use crate::model::{Pid, Tid};
use crate::unwind::sample::{FrameRules, SampledState};

use super::moment;
use super::state::{Loads, Ordered, PARALLEL_UNWIND_THRESHOLD, Pair, Pairs, PreUnwound};
use super::{Processor, Unpaired, Waiting, code_at, record_at, span_with, unwind_with_modules};

impl Processor {
    pub fn ingest(&mut self, batch: &[u8], watermark: Option<u64>) {
        let mut batches = std::mem::take(&mut self.reorder.batches);
        let added = batches.copy(batch);
        let blocks = span_with(self.reorder.loading_blocks.take(), &added);
        self.ingest_blocks(batches, blocks, watermark);
    }

    #[cfg(test)]
    pub fn ingest_events(
        &mut self,
        events: Vec<crate::target::sample_event::SampleEvent>,
        watermark: Option<u64>,
    ) {
        let mut batches = std::mem::take(&mut self.reorder.batches);
        let added = batches.push_events(events);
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
            let mut cursor = 0;
            while let Some(Ok((record, _, next_cursor))) = batches.next_in_block(
                block,
                cursor,
                &outputs,
                &self.sink.raw_ids,
                self.sink.fixed_periods(),
            ) {
                cursor = next_cursor;
                self.observe_early(&record);
                if let decode::Record::Fork { pid, ppid, tid, .. } = record
                    && tid == pid.leader()
                    && pid != ppid
                    && let Some(interpreted) = self.probes.interpreted.as_mut()
                {
                    interpreted.forked(ppid, pid);
                }
            }
        }
        for block in blocks {
            let mut cursor = 0;
            while let Some(Ok((record, _, next_cursor))) = batches.next_in_block(
                block,
                cursor,
                &outputs,
                &self.sink.raw_ids,
                self.sink.fixed_periods(),
            ) {
                cursor = next_cursor;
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
        let loading_before = self.stats.loading;
        self.process_blocks(batches, blocks, watermark);
        let loading_delta = self.stats.loading.saturating_sub(loading_before);
        self.stats.ingesting += self
            .own_cpu()
            .saturating_sub(began)
            .saturating_sub(loading_delta);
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
        let moment = sampler_wire::is_moment(data);
        self.supersede(unpaired, key, moment);
        if !moment {
            self.output_drained(pid, key, data);
            if !had_runtime {
                deferred_outputs.push((pid, key, index));
            }
        }
        unpaired.push(Waiting {
            of: (key.0, key.1),
            time: key.2,
            index,
            moment,
        });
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
        let mut cursor = BlockCursor {
            held,
            next_held: 0,
            block: blocks.start,
            end: blocks.end,
            offset: 0,
        };

        while let Some(decoded) = next_batch_record(
            &batches,
            &mut records,
            &mut cursor,
            &outputs,
            &self.sink.raw_ids,
            self.sink.fixed_periods(),
        ) {
            let Ok((record, index)) = decoded else {
                self.sink.builder.count(AccountKind::Malformed as u32, 1);
                continue;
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
                    let pair = take_pair(&mut unpaired, key);
                    paired_outputs.extend(pair.runtime.map(|(_, output)| output));
                    if pair.records().next().is_some() {
                        pairs.insert(index, pair);
                    }
                }
                decode::Record::Mmap(_) | decode::Record::Comm { exec: true, .. } => {
                    self.observe_early(&record);
                    mappings.push((time, index));
                }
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
            let still_live = paired_outputs.contains(&index)
                || unpaired.iter().any(|waiting| waiting.index == index);
            if !still_live {
                continue;
            }
            let at = record_at(records, index);
            if let Some(Ok(decode::Record::Output { data, .. })) = batches.decode_of(at, outputs) {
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
            let pair = pairs.get(&index).copied().unwrap_or_default().map(record);
            if stopped.is_some() || watermark.is_some_and(|watermark| time > watermark) {
                self.reorder.held.extend(pair.records());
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
                self.unwind_sample_run((run, records, pairs), batches, outputs, &mut preunwound);
                for (&(sample_time, sample_index), pre) in run.iter().zip(preunwound.iter_mut()) {
                    let pre = pre.take();
                    let sample_at = record(sample_index);
                    let sample_pair = pairs
                        .get(&sample_index)
                        .copied()
                        .unwrap_or_default()
                        .map(record);
                    if stopped.is_some() {
                        self.reorder.held.extend(sample_pair.records());
                        self.reorder.held.push(sample_at);
                        continue;
                    }
                    self.pair(sample_pair, batches, outputs);
                    if let Some(Ok(decode::Record::Sample(sample))) = batches.decode_at(
                        sample_at,
                        outputs,
                        &self.sink.raw_ids,
                        self.sink.fixed_periods(),
                    ) {
                        self.process_sample_record(sample, pre);
                    }
                    if self.reorder.stopped.is_some() {
                        self.reorder.held.extend(sample_pair.records());
                        self.reorder.held.push(sample_at);
                        stopped = Some(sample_time);
                    }
                }
                self.unwind.parallel_results = preunwound;
                pos = run_end;
                continue;
            }

            self.pair(pair, batches, outputs);

            if let Some(Ok(record)) =
                batches.decode_at(at, outputs, &self.sink.raw_ids, self.sink.fixed_periods())
            {
                self.process(record);
            }

            if self.reorder.stopped.is_some() {
                self.reorder.held.extend(pair.records());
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
            match batches.decode_at(at, outputs, &self.sink.raw_ids, self.sink.fixed_periods()) {
                Some(Ok(decode::Record::Sample(_))) => end += 1,
                _ => break,
            }
        }
        (end > start).then_some(end)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "parallel sample-run preparation and rayon unwind batching shares one scratch buffer"
    )]
    pub(super) fn unwind_sample_run(
        &mut self,
        (run, records, pairs): Ordered<'_>,
        batches: &Batches,
        outputs: &[u64],
        out: &mut Vec<Option<PreUnwound>>,
    ) {
        self.unwind.parallel_modules.clear();
        for &(_, index) in run {
            let at = record_at(records, index);
            if let Some(Ok(decode::Record::Sample(sample))) =
                batches.decode_at(at, outputs, &self.sink.raw_ids, self.sink.fixed_periods())
            {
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
        let fixed_periods = self.sink.fixed_periods();
        let limit = self.unwind.limit;
        let stack_bytes = self.unwind.stack_bytes;
        let registers_at = self.unwind.registers_at;
        let exact_pids = self.sink.exact_pids.as_ref();

        let unwind_one = |scratch: &mut (
            Vec<(crate::unwind::DwarfRegister, u64)>,
            Vec<u64>,
            FrameRules,
        ),
                          &(_, index): &(u64, usize)|
         -> Option<PreUnwound> {
            let at = record_at(records, index);
            let Some(Ok(decode::Record::Sample(sample))) =
                batches.decode_at(at, outputs, raw_ids, fixed_periods)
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
            let pair = pairs.get(&index).copied().unwrap_or_default();
            let bytes = |index| output_bytes(batches, record_at(records, index), outputs);
            let moment = pair.moment.and_then(bytes);
            let moment = moment.and_then(|bytes| sampler_wire::decode_moment(bytes).ok());
            let runtime = pair.runtime.and_then(|(_, index)| bytes(index));
            let go = sampler_wire::go_stacks(runtime);
            let stack = moment::read(&sample, moment.as_ref(), registers_at, (registers, chain));
            let mut frames = Vec::new();
            let end = unwind_with_modules(
                &modules,
                rules,
                SampledState {
                    registers,
                    stack: stack.bytes,
                    chain,
                    others: go.as_ref().map(|go| go as _),
                },
                stack.asked,
                (limit, stack_bytes),
                &mut frames,
            );
            Some(PreUnwound {
                frames,
                end,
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

    /// Drops the record that waits for a sample on the same thread and CPU, as each
    /// comes just before its own.
    fn supersede(
        &mut self,
        unpaired: &mut Unpaired,
        (tid, cpu, _): interpreted::RecordKey,
        moment: bool,
    ) {
        let same = |waiting: &Waiting| waiting.of == (tid, cpu) && waiting.moment == moment;
        if let Some(index) = unpaired.iter().position(same) {
            let superseded = unpaired.remove(index);
            if let Some(interpreted) = self.probes.interpreted.as_mut().filter(|_| !moment) {
                interpreted.dropped((tid, cpu, superseded.time));
            }
        }
    }

    pub(super) fn output_drained(
        &mut self,
        pid: Pid,
        (tid, cpu, time): (Tid, u32, u64),
        data: &[u8],
    ) {
        let (processes, images) = (&self.modules.processes, &self.modules.images);
        let Some(interpreted) = self.probes.interpreted.as_mut() else {
            return;
        };
        let code = |address| code_at(processes, images, pid, address);
        interpreted.drained(pid, (tid, cpu, time), data, &code);
    }

    /// Copies out what BPF recorded for the next sample to be processed.
    fn pair(&mut self, pair: Pair<RecordAt>, batches: &Batches, outputs: &[u64]) {
        self.recycle_paired();
        let mut copy = |at| {
            let data = output_bytes(batches, at, outputs)?;
            let mut kept = self.probes.spare_bytes.pop().unwrap_or_default();
            kept.clear();
            kept.extend_from_slice(data);
            Some(kept)
        };
        let runtime = pair.runtime.and_then(|(key, at)| Some((key, copy(at)?)));
        let moment = pair.moment.and_then(&mut copy);
        self.probes.paired = Pair { runtime, moment };
    }

    pub(super) fn hold_unpaired(
        &mut self,
        unpaired: Unpaired,
        records: &[RecordAt],
        watermark: Option<u64>,
    ) {
        for Waiting {
            of: (tid, cpu),
            time,
            index,
            moment,
        } in unpaired
        {
            if watermark.is_some_and(|watermark| {
                time.saturating_add(interpreted::PAIRING_SLACK) > watermark
            }) {
                self.reorder.held.push(record_at(records, index));
            } else if let Some(interpreted) = &mut self.probes.interpreted
                && !moment
            {
                interpreted.dropped((tid, cpu, time));
            }
        }
    }
}

struct BlockCursor {
    held: usize,
    next_held: usize,
    block: u64,
    end: u64,
    offset: usize,
}

fn next_batch_record<'a>(
    batches: &'a Batches,
    records: &mut Vec<RecordAt>,
    cursor: &mut BlockCursor,
    outputs: &[u64],
    raw_ids: &[u64],
    fixed_periods: decode::FixedPeriods<'_>,
) -> Option<Result<(decode::Record<'a>, usize), decode::Malformed>> {
    loop {
        if let Some(&at) = records
            .get(cursor.next_held)
            .filter(|_| cursor.next_held < cursor.held)
        {
            let index = cursor.next_held;
            cursor.next_held += 1;
            if let Some(res) = batches.decode_at(at, outputs, raw_ids, fixed_periods) {
                return Some(res.map(|record| (record, index)));
            }
            continue;
        }
        if cursor.block >= cursor.end {
            return None;
        }
        match batches.next_in_block(cursor.block, cursor.offset, outputs, raw_ids, fixed_periods) {
            Some(Ok((record, at, next_offset))) => {
                records.push(at);
                cursor.offset = next_offset;
                return Some(Ok((record, records.len() - 1)));
            }
            Some(Err(err)) => {
                cursor.block += 1;
                cursor.offset = 0;
                return Some(Err(err));
            }
            None => {
                cursor.block += 1;
                cursor.offset = 0;
            }
        }
    }
}

fn output_bytes<'a>(batches: &'a Batches, at: RecordAt, outputs: &[u64]) -> Option<&'a [u8]> {
    match batches.decode_of(at, outputs) {
        Some(Ok(decode::Record::Output { data, .. })) => Some(data),
        _ => None,
    }
}

/// Takes what BPF recorded just before a sample on this thread and CPU.
///
/// It is the sample's own: `supersede` drops what BPF recorded for a lost one, and BPF
/// drops a sample whose record has no room. Their times do not say, as a virtual machine
/// can be paused for any time between the two.
fn take_pair(unpaired: &mut Unpaired, of: (Tid, u32)) -> Pair<usize> {
    let mut pair = Pair::default();
    unpaired.retain(|waiting| {
        if waiting.of != of {
            return true;
        }
        if waiting.moment {
            pair.moment = Some(waiting.index);
        } else {
            pair.runtime = Some(((of.0, of.1, waiting.time), waiting.index));
        }
        false
    });
    pair
}
