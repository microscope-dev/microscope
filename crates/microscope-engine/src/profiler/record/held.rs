//! Pools raw `perf` drain blocks and structured OS-neutral sample event batches,
//! pinning only blocks referenced by records held past the time watermark.
//!
//! Once more than `MOST_KEPT` blocks accumulate, older held records are compacted
//! into a single block so one straggler cannot pin unbounded memory.

use std::collections::VecDeque;

use crate::profiler::perf_decode as decode;
use crate::profiler::perf_types::Blocks;
use crate::target::sample_event::{SampleBlock, SampleEvent};

const MOST_KEPT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecordAt {
    PerfBytes {
        block: u64,
        start: usize,
        length: usize,
    },
    Event {
        block: u64,
        index: usize,
    },
}

impl RecordAt {
    const fn block(self) -> u64 {
        match self {
            Self::PerfBytes { block, .. } | Self::Event { block, .. } => block,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Batches {
    kept: VecDeque<Option<SampleBlock>>,

    first: u64,

    blocks: Blocks,

    pinned: Vec<bool>,
}

impl Batches {
    pub(super) fn fill(&mut self, drain: impl FnOnce(&mut Blocks)) -> std::ops::Range<u64> {
        drain(&mut self.blocks);
        let from = self.end();
        self.kept.extend(self.blocks.filled.drain(..).map(Some));
        from..self.end()
    }

    pub(super) fn copy(&mut self, bytes: &[u8]) -> std::ops::Range<u64> {
        if bytes.is_empty() {
            return self.end()..self.end();
        }

        let mut block = self.take_emptied_bytes();
        block.clear();
        block.extend_from_slice(bytes);
        let from = self.end();
        self.kept.push_back(Some(SampleBlock::PerfBytes(block)));
        from..self.end()
    }

    #[cfg(test)]
    pub(super) fn push_events(&mut self, events: Vec<SampleEvent>) -> std::ops::Range<u64> {
        if events.is_empty() {
            return self.end()..self.end();
        }
        let from = self.end();
        self.kept.push_back(Some(SampleBlock::Events(events)));
        from..self.end()
    }

    fn take_emptied_bytes(&mut self) -> Vec<u8> {
        let emptied = &mut self.blocks.emptied;
        let roomiest = emptied
            .iter()
            .enumerate()
            .filter_map(|(at, block)| match block {
                SampleBlock::PerfBytes(bytes) => Some((at, bytes.capacity())),
                SampleBlock::Events(_) => None,
            })
            .max_by_key(|&(_, cap)| cap)
            .map(|(at, _)| at);
        match roomiest.map(|at| emptied.swap_remove(at)) {
            Some(SampleBlock::PerfBytes(bytes)) => bytes,
            _ => Vec::new(),
        }
    }

    fn take_emptied_events(&mut self) -> Vec<SampleEvent> {
        let emptied = &mut self.blocks.emptied;
        let roomiest = emptied
            .iter()
            .enumerate()
            .filter_map(|(at, block)| match block {
                SampleBlock::Events(events) => Some((at, events.capacity())),
                SampleBlock::PerfBytes(_) => None,
            })
            .max_by_key(|&(_, cap)| cap)
            .map(|(at, _)| at);
        match roomiest.map(|at| emptied.swap_remove(at)) {
            Some(SampleBlock::Events(events)) => events,
            _ => Vec::new(),
        }
    }

    fn end(&self) -> u64 {
        self.first + self.kept.len() as u64
    }

    fn block(&self, block: u64) -> Option<&SampleBlock> {
        let found = block
            .checked_sub(self.first)
            .and_then(|at| usize::try_from(at).ok())
            .and_then(|at| self.kept.get(at))
            .and_then(Option::as_ref);
        debug_assert!(found.is_some(), "block {block} was emptied");
        found
    }

    fn perf_slice(&self, block: u64, start: usize, length: usize) -> &[u8] {
        let bytes = match self.block(block) {
            Some(SampleBlock::PerfBytes(bytes)) => bytes.get(start..start + length),
            _ => None,
        };
        debug_assert!(bytes.is_some(), "block {block} {start}..+{length} invalid");
        bytes.unwrap_or_default()
    }

    /// Decodes the next record at `cursor` within `block`, returning the record,
    /// its stable [`RecordAt`] handle, and the next cursor within the block.
    pub(super) fn next_in_block(
        &self,
        block: u64,
        cursor: usize,
        outputs: &[u64],
        raw_ids: &[u64],
        fixed_periods: decode::FixedPeriods<'_>,
    ) -> Option<Result<(decode::Record<'_>, RecordAt, usize), decode::Malformed>> {
        match self.block(block)? {
            SampleBlock::PerfBytes(bytes) => {
                let rest = bytes.get(cursor..)?;
                if rest.is_empty() {
                    return None;
                }
                match decode::next_with_options(rest, outputs, raw_ids, fixed_periods)? {
                    Ok((record, length)) => Some(Ok((
                        record,
                        RecordAt::PerfBytes {
                            block,
                            start: cursor,
                            length,
                        },
                        cursor + length,
                    ))),
                    Err(err) => Some(Err(err)),
                }
            }
            SampleBlock::Events(events) => {
                let event = events.get(cursor)?;
                Some(Ok((
                    event.as_record(),
                    RecordAt::Event {
                        block,
                        index: cursor,
                    },
                    cursor + 1,
                )))
            }
        }
    }

    /// Decodes a previously indexed [`RecordAt`] handle.
    pub(super) fn decode_at(
        &self,
        at: RecordAt,
        outputs: &[u64],
        raw_ids: &[u64],
        fixed_periods: decode::FixedPeriods<'_>,
    ) -> Option<Result<decode::Record<'_>, decode::Malformed>> {
        match at {
            RecordAt::PerfBytes {
                block,
                start,
                length,
            } => decode::next_with_options(
                self.perf_slice(block, start, length),
                outputs,
                raw_ids,
                fixed_periods,
            )
            .map(|res| res.map(|(record, _)| record)),
            RecordAt::Event { block, index } => match self.block(block)? {
                SampleBlock::Events(events) => Some(Ok(events.get(index)?.as_record())),
                SampleBlock::PerfBytes(_) => None,
            },
        }
    }

    /// Decodes a previously indexed [`RecordAt`] with default raw-id/period options.
    pub(super) fn decode_of(
        &self,
        at: RecordAt,
        outputs: &[u64],
    ) -> Option<Result<decode::Record<'_>, decode::Malformed>> {
        match at {
            RecordAt::PerfBytes {
                block,
                start,
                length,
            } => decode::next_of(self.perf_slice(block, start, length), outputs)
                .map(|res| res.map(|(record, _)| record)),
            RecordAt::Event { block, index } => match self.block(block)? {
                SampleBlock::Events(events) => Some(Ok(events.get(index)?.as_record())),
                SampleBlock::PerfBytes(_) => None,
            },
        }
    }

    pub(super) fn release(&mut self, held: &mut [RecordAt]) {
        if self.kept.len() > MOST_KEPT {
            let older = self.first + (self.kept.len() / 2) as u64;
            let has_old_bytes = held
                .iter()
                .any(|at| matches!(at, RecordAt::PerfBytes { block, .. } if *block < older));
            if has_old_bytes {
                let mut together = self.take_emptied_bytes();
                together.clear();
                let number = self.end();
                for at in held.iter_mut() {
                    if let RecordAt::PerfBytes {
                        block,
                        start,
                        length,
                    } = *at
                        && block < older
                    {
                        let new_start = together.len();
                        together.extend_from_slice(self.perf_slice(block, start, length));
                        *at = RecordAt::PerfBytes {
                            block: number,
                            start: new_start,
                            length,
                        };
                    }
                }
                self.kept.push_back(Some(SampleBlock::PerfBytes(together)));
            }

            let has_old_events = held
                .iter()
                .any(|at| matches!(at, RecordAt::Event { block, .. } if *block < older));
            if has_old_events {
                let mut together = self.take_emptied_events();
                together.clear();
                let number = self.end();
                for at in held.iter_mut() {
                    if let RecordAt::Event { block, index } = *at
                        && block < older
                        && let Some(SampleBlock::Events(events)) = self.block(block)
                        && let Some(event) = events.get(index)
                    {
                        let new_index = together.len();
                        together.push(event.clone());
                        *at = RecordAt::Event {
                            block: number,
                            index: new_index,
                        };
                    }
                }
                self.kept.push_back(Some(SampleBlock::Events(together)));
            }
        }

        self.pinned.clear();
        self.pinned.resize(self.kept.len(), false);
        for at in held.iter() {
            if let Some(pinned) = at
                .block()
                .checked_sub(self.first)
                .and_then(|at| usize::try_from(at).ok())
                .and_then(|at| self.pinned.get_mut(at))
            {
                *pinned = true;
            }
        }

        for (kept, &pinned) in self.kept.iter_mut().zip(&self.pinned) {
            if !pinned && let Some(mut block) = kept.take() {
                match &mut block {
                    SampleBlock::PerfBytes(bytes) => bytes.clear(),
                    SampleBlock::Events(events) => events.clear(),
                }
                self.blocks.emptied.push(block);
            }
        }
        while self.kept.front().is_some_and(Option::is_none) {
            self.kept.pop_front();
            self.first += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Pid, Tid};

    fn fill(batches: &mut Batches, records: &[&[u8]]) -> std::ops::Range<u64> {
        batches.fill(|blocks| {
            for bytes in records {
                let mut block = match blocks.emptied.pop() {
                    Some(SampleBlock::PerfBytes(b)) => b,
                    _ => Vec::new(),
                };
                block.clear();
                block.extend_from_slice(bytes);
                blocks.filled.push(SampleBlock::PerfBytes(block));
            }
        })
    }

    #[test]
    fn a_held_record_keeps_only_its_own_block() {
        let mut batches = Batches::default();
        let blocks = fill(&mut batches, &[b"abcdef", b"ghij", b"kl"]);
        let middle = blocks.start + 1;
        let buffer = match batches.block(middle) {
            Some(SampleBlock::PerfBytes(bytes)) => bytes.as_ptr(),
            _ => panic!("expected perf bytes"),
        };
        let mut held = vec![RecordAt::PerfBytes {
            block: middle,
            start: 1,
            length: 2,
        }];
        batches.release(&mut held);
        assert_eq!(batches.perf_slice(middle, 1, 2), b"hi");
        assert_eq!(batches.blocks.emptied.len(), 2, "the blocks around it");

        fill(&mut batches, &[b"mn"]);
        batches.release(&mut held);
        assert_eq!(batches.perf_slice(middle, 1, 2), b"hi");
        let after_ptr = match batches.block(middle) {
            Some(SampleBlock::PerfBytes(bytes)) => bytes.as_ptr(),
            _ => panic!("expected perf bytes"),
        };
        assert_eq!(after_ptr, buffer);

        batches.release(&mut []);
        assert!(batches.kept.is_empty());
        assert_eq!(batches.blocks.emptied.len(), 3);
    }

    #[test]
    fn a_record_held_too_long_is_copied_out_of_its_block() {
        let mut batches = Batches::default();
        let first = fill(&mut batches, &[b"abc"]).start;
        let mut held = vec![RecordAt::PerfBytes {
            block: first,
            start: 0,
            length: 3,
        }];
        for _ in 0..MOST_KEPT {
            fill(&mut batches, &[b"xyz"]);
            batches.release(&mut held);
            let RecordAt::PerfBytes {
                block,
                start,
                length,
            } = held[0]
            else {
                panic!("expected perf bytes");
            };
            assert_eq!(batches.perf_slice(block, start, length), b"abc");
        }

        assert_ne!(
            held[0],
            RecordAt::PerfBytes {
                block: first,
                start: 0,
                length: 3
            },
            "copied out"
        );
        assert!(
            batches.kept.len() <= MOST_KEPT / 2 + 2,
            "{}",
            batches.kept.len()
        );
        batches.release(&mut []);
        assert!(batches.kept.is_empty());
    }

    #[test]
    fn structured_event_blocks_compact_and_release_cleanly() {
        let mut batches = Batches::default();
        let first = batches
            .push_events(vec![SampleEvent::Exit {
                pid: Pid::new(42),
                tid: Tid::new(42),
                time: 100,
            }])
            .start;
        let mut held = vec![RecordAt::Event {
            block: first,
            index: 0,
        }];
        for t in 0..MOST_KEPT {
            batches.push_events(vec![SampleEvent::Lost {
                count: 1,
                time: 200 + t as u64,
            }]);
            batches.release(&mut held);
            assert!(matches!(
                batches.decode_of(held[0], &[]),
                Some(Ok(decode::Record::Exit { time: 100, .. }))
            ));
        }
        assert_ne!(
            held[0],
            RecordAt::Event {
                block: first,
                index: 0
            },
            "compacted out of original block"
        );
        batches.release(&mut []);
        assert!(batches.kept.is_empty());
    }
}
