//! Finalization and sorting of a [`CaptureRecorder`] into a columnar [`Capture`].

use crate::capture::Capture;
use crate::capture::records::{
    Account, NONE, OffCpu, OffCpuTable, RangesTable, Sample, SamplesTable, Setting, SettingsTable,
    ThreadRange, ThreadRangesTable, Zone, ZoneRange, ZoneRangesTable, ZonesTable,
};
use crate::image::StrId;

use super::{CaptureRecorder, index, range};

impl CaptureRecorder {
    #[must_use]
    pub fn finish(self) -> Capture {
        let capture = self.assemble();

        if cfg!(debug_assertions)
            && let Err(error) = capture.validate()
        {
            debug_assert!(false, "the builder's capture is invalid: {error}");
        }

        capture
    }

    pub fn finish_read(self) -> Result<Capture, String> {
        let capture = self.assemble();
        capture.validate()?;
        Ok(capture)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "assembles and validates/sorts all capture tables in one place"
    )]
    fn assemble(self) -> Capture {
        let _span = crate::span!("capture build");
        let (grouped_samples, sample_ranges) = grouped(self.samples);
        let has_multi_event = grouped_samples.iter().any(|(_, event)| *event != 0);
        let (samples, sample_events) = if has_multi_event {
            let mut s = SamplesTable::with_capacity(grouped_samples.len());
            let mut e = Vec::with_capacity(grouped_samples.len());
            for (row, event) in grouped_samples {
                s.push(row);
                e.push(event);
            }
            (s, e)
        } else {
            (
                grouped_samples.into_iter().map(|(row, _)| row).collect(),
                Vec::new(),
            )
        };
        let (off_cpu_rows, off_cpu_ranges) = grouped(self.off_cpu);
        let off_cpu: OffCpuTable = off_cpu_rows.into_iter().collect();
        let frame_symbols: RangesTable = if self.symbols.is_empty() {
            RangesTable::new()
        } else {
            (0..self.frames.len())
                .map(|frame| {
                    self.symbols
                        .get(&index(frame))
                        .copied()
                        .unwrap_or_else(|| range(0, 0))
                })
                .collect()
        };

        let mut zones = ZonesTable::new();
        let mut zone_ranges = ZoneRangesTable::new();

        for (thread, group) in self.zones {
            for (depth, group) in depths(group).into_iter().enumerate() {
                zone_ranges.push(ZoneRange {
                    thread,
                    depth: index(depth),
                    start: index(zones.len()),
                    count: index(group.len()),
                });
                zones.extend(group);
            }
        }

        let mut plots = self.plots;
        if !plots.is_sorted_by_key(|plot| (plot.site, plot.time)) {
            plots.sort_by_key(|plot| (plot.site, plot.time));
        }
        let mut markers = self.markers;
        if !markers.is_sorted_by_key(|marker| (marker.time, marker.thread)) {
            markers.sort_by_key(|marker| (marker.time, marker.thread));
        }
        let mut gaps = self.gaps;
        if !gaps.is_sorted_by_key(|gap| gap.start) {
            gaps.sort_by_key(|gap| gap.start);
        }

        let mut covered = i64::MIN;
        gaps.retain_mut(|gap| {
            gap.start = gap.start.max(covered);
            covered = covered.max(gap.end);
            gap.start <= gap.end
        });
        let mut task_waits = self.task_waits;
        if !task_waits.is_sorted_by_key(|wait| (wait.time, wait.task)) {
            task_waits.sort_by_key(|wait| (wait.time, wait.task));
        }
        let mut strings = self.strings;
        let settings: SettingsTable = self
            .settings
            .iter()
            .map(|(key, value)| {
                let key = strings.push(key).map_or(NONE, |StrId(id)| id);
                let value = strings.push(value).map_or(NONE, |StrId(id)| id);
                Setting { key, value }
            })
            .collect();
        Capture {
            strings: strings.into_bytes(),
            settings,
            modules: self.modules.into_iter().collect(),
            processes: self.processes.into_iter().collect(),
            threads: self.threads.into_iter().collect(),
            mappings: self.mappings.into_iter().collect(),
            frames: self.frames.into_iter().collect(),
            stacks: self.stacks.into_iter().collect(),
            samples,
            sample_events,
            sample_ranges,
            frame_symbols,
            lines: self.lines.into_iter().collect(),
            functions: self.functions.into_iter().collect(),
            accounting: self
                .accounts
                .into_iter()
                .map(|(kind, value)| Account { kind, value })
                .collect(),
            off_cpu,
            off_cpu_ranges,
            sites: self.sites.into_iter().collect(),
            zones,
            zone_ranges,
            plots: plots.into_iter().collect(),
            markers: markers.into_iter().collect(),
            tasks: self.tasks.into_iter().collect(),
            task_waits: task_waits.into_iter().collect(),
            gaps: gaps.into_iter().collect(),
            syscalls: self.syscalls.into_iter().collect(),
            syscall_blobs: self.syscall_blobs,
            syscall_notes: self.syscall_notes.into_iter().collect(),
            syscall_stats: self.syscall_stats.into_iter().collect(),
            syscall_errnos: self.syscall_errnos.into_iter().collect(),
        }
    }
}

fn grouped<T: Timed>(by_thread: Vec<Vec<T>>) -> (Vec<T>, ThreadRangesTable) {
    let mut rows = Vec::with_capacity(by_thread.iter().map(Vec::len).sum());
    let mut ranges = ThreadRangesTable::new();
    for (thread, mut samples) in by_thread.into_iter().enumerate() {
        if samples.is_empty() {
            continue;
        }

        if !samples.is_sorted_by_key(T::time) {
            samples.sort_by_key(T::time);
        }
        ranges.push(ThreadRange {
            thread: index(thread),
            start: index(rows.len()),
            count: index(samples.len()),
        });
        rows.extend(samples);
    }

    (rows, ranges)
}

/// Packs per-thread zones (pushed inner-before-outer on close) into
/// non-overlapping depth tracks; `(start, Reverse(end), Reverse(order))` opens
/// outer zones first.
fn depths(zones: Vec<Zone>) -> Vec<Vec<Zone>> {
    let mut zones: Vec<(usize, Zone)> = zones.into_iter().enumerate().collect();
    zones.sort_unstable_by_key(|(order, zone)| {
        (
            zone.start,
            std::cmp::Reverse(zone.end),
            std::cmp::Reverse(*order),
        )
    });
    let zones = zones.into_iter().map(|(_, zone)| zone);
    let mut depths: Vec<Vec<Zone>> = Vec::new();
    let mut open: Vec<i64> = Vec::new();

    for zone in zones {
        while open.last().is_some_and(|&end| end <= zone.start) {
            open.pop();
        }

        let depth = open.len();
        open.push(zone.end);

        match depths.get_mut(depth) {
            Some(depth) => depth.push(zone),
            None => depths.push(vec![zone]),
        }
    }

    depths
}

trait Timed {
    fn time(&self) -> i64;
}

impl Timed for (Sample, u32) {
    fn time(&self) -> i64 {
        self.0.time
    }
}

impl Timed for OffCpu {
    fn time(&self) -> i64 {
        self.time
    }
}
