use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Profile, ProfileFileError, ReadProfile};
use crate::capture::CaptureBuilder;

const EXTENSION: &str = "usprof";

/// Per-execution metadata supplied by `--repeat` when merging independent runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunMeta {
    pub wall_ns: Option<u64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub interrupted: bool,
}

/// Persisted metadata for one repetition inside a merged `--repeat` capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub index: u32,
    pub wall_ns: Option<u64>,
    pub weight: u64,
    pub sampled_cpu_ns: u64,
    pub counted_cpu_ns: u64,
    pub samples: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub interrupted: bool,
    pub included: bool,
    pub cycles: Option<u64>,
    pub instructions: Option<u64>,
    pub process_rows: Vec<u32>,
    pub thread_rows: Vec<u32>,
}

impl RunRecord {
    fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("index".to_owned(), self.index.into());
        if let Some(wall_ns) = self.wall_ns {
            map.insert("wall_ns".to_owned(), wall_ns.into());
        }
        map.insert("weight".to_owned(), self.weight.into());
        map.insert("sampled_cpu_ns".to_owned(), self.sampled_cpu_ns.into());
        map.insert("counted_cpu_ns".to_owned(), self.counted_cpu_ns.into());
        map.insert("samples".to_owned(), self.samples.into());
        if let Some(code) = self.exit_code {
            map.insert("exit_code".to_owned(), code.into());
        }
        if let Some(sig) = self.signal {
            map.insert("signal".to_owned(), sig.into());
        }
        if self.interrupted {
            map.insert("interrupted".to_owned(), true.into());
        }
        if !self.included {
            map.insert("included".to_owned(), false.into());
        }
        if let Some(cycles) = self.cycles {
            map.insert("cycles".to_owned(), cycles.into());
        }
        if let Some(instructions) = self.instructions {
            map.insert("instructions".to_owned(), instructions.into());
        }
        if !self.process_rows.is_empty() {
            map.insert("process_rows".to_owned(), self.process_rows.clone().into());
        }
        if !self.thread_rows.is_empty() {
            map.insert("thread_rows".to_owned(), self.thread_rows.clone().into());
        }
        serde_json::Value::Object(map)
    }

    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let obj = value.as_object()?;
        let u32_vec = |key: &str| -> Vec<u32> {
            obj.get(key)
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                        .collect()
                })
                .unwrap_or_default()
        };
        Some(Self {
            index: u32::try_from(obj.get("index")?.as_u64()?).ok()?,
            wall_ns: obj.get("wall_ns").and_then(serde_json::Value::as_u64),
            weight: obj.get("weight")?.as_u64()?,
            sampled_cpu_ns: obj
                .get("sampled_cpu_ns")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            counted_cpu_ns: obj
                .get("counted_cpu_ns")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            samples: obj.get("samples")?.as_u64()?,
            exit_code: obj
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            signal: obj
                .get("signal")
                .and_then(serde_json::Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            interrupted: obj
                .get("interrupted")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            included: obj
                .get("included")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            cycles: obj.get("cycles").and_then(serde_json::Value::as_u64),
            instructions: obj.get("instructions").and_then(serde_json::Value::as_u64),
            process_rows: u32_vec("process_rows"),
            thread_rows: u32_vec("thread_rows"),
        })
    }
}

fn ended(path: &Path) -> Option<u64> {
    (path.extension()? == EXTENSION)
        .then_some(())
        .and_then(|()| path.file_stem()?.to_str()?.parse().ok())
}

fn segments(directory: &Path) -> std::io::Result<Vec<(u64, PathBuf)>> {
    let mut segments = Vec::new();

    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if let Some(ended) = ended(&path) {
            segments.push((ended, path));
        }
    }

    segments.sort_unstable();
    Ok(segments)
}

fn milliseconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

impl Profile {
    pub fn write_segment(&self, directory: &Path, keep: Duration) -> std::io::Result<PathBuf> {
        let now = SystemTime::now();
        let ended = milliseconds(now);

        let mut name = ended;
        let path = loop {
            let path = directory.join(format!("{name:016}.{EXTENSION}"));
            if !path.try_exists()? {
                break path;
            }

            name += 1;
        };

        let partial = directory.join(format!(".{name:016}.{EXTENSION}.partial"));
        self.write(&partial)?;
        std::fs::rename(&partial, &path)?;

        let oldest = milliseconds(now.checked_sub(keep).unwrap_or(SystemTime::UNIX_EPOCH));
        for (ended, old) in segments(directory)? {
            if ended < oldest {
                std::fs::remove_file(old)?;
            }
        }

        Ok(path)
    }

    pub fn read_segments(directory: &Path) -> Result<ReadProfile, ProfileFileError> {
        let segments = segments(directory)?;
        if segments.is_empty() {
            return Err(ProfileFileError::Invalid(format!(
                "{} has no recording segments",
                directory.display()
            )));
        }

        let mut builder = CaptureBuilder::new();
        let mut truncated = false;
        let mut chunks = 0;

        for (_, path) in &segments {
            let read = Self::from_bytes(&std::fs::read(path)?).map_err(|error| {
                ProfileFileError::Invalid(format!("{}: {error}", path.display()))
            })?;
            builder.absorb(&read.profile.capture);
            truncated |= read.truncated;
            chunks += read.chunks;
        }

        let capture = builder.finish_read().map_err(|error| {
            ProfileFileError::Invalid(format!(
                "the segments in {} do not merge: {error}",
                directory.display()
            ))
        })?;

        Ok(ReadProfile {
            profile: Self::from_capture(capture),
            truncated,
            chunks,
        })
    }

    /// Returns the persisted per-repetition metadata for a `--repeat` capture,
    /// or `None` for single-run or older merged captures that predate per-run records.
    #[must_use]
    pub fn run_records(&self) -> Option<Vec<RunRecord>> {
        let raw = self.setting("run records")?;
        let arr = serde_json::from_str::<serde_json::Value>(raw).ok()?;
        let records: Option<Vec<RunRecord>> =
            arr.as_array()?.iter().map(RunRecord::from_json).collect();
        records.filter(|records| !records.is_empty())
    }

    /// Returns the 1-indexed repetition record, if available.
    #[must_use]
    pub fn run_record(&self, index: u32) -> Option<RunRecord> {
        self.run_records()?
            .into_iter()
            .find(|record| record.index == index)
    }

    /// Merge multiple independent recordings (such as `--repeat` runs) into a
    /// single aggregate profile, summing additive PMU hardware counters and
    /// cycle-weighting `TopDown` L1 percentages.
    pub fn merge_runs(profiles: &[Self]) -> Result<Self, ProfileFileError> {
        let pairs: Vec<(&Self, RunMeta)> = profiles
            .iter()
            .map(|profile| (profile, RunMeta::default()))
            .collect();
        Self::merge_runs_with_meta(&pairs)
    }

    /// Like [`Self::merge_runs`], preserving per-repetition wall duration,
    /// exit status, interruption state, counters, and remapped thread rows so
    /// individual repetitions can be inspected or selected later.
    #[expect(
        clippy::cast_precision_loss,
        clippy::too_many_lines,
        reason = "aggregates per-run records, PMU counters, and TopDown L1 averages"
    )]
    pub fn merge_runs_with_meta(runs: &[(&Self, RunMeta)]) -> Result<Self, ProfileFileError> {
        use super::pmu_keys;

        let Some(((first, first_meta), rest)) = runs.split_first() else {
            return Err(ProfileFileError::Invalid(
                "cannot merge zero profiles".to_owned(),
            ));
        };
        if rest.is_empty() && first_meta.wall_ns.is_none() && first_meta.exit_code.is_none() {
            return Ok((*first).clone());
        }

        let mut builder = CaptureBuilder::new();
        let mut records: Vec<RunRecord> = Vec::with_capacity(runs.len());
        let mut next_index = 1_u32;

        for &(profile, meta) in runs {
            let remap = builder.absorb_run(&profile.capture);
            if let Some(existing_records) = profile.run_records() {
                for mut rec in existing_records {
                    rec.index = next_index;
                    next_index = next_index.saturating_add(1);
                    rec.process_rows = rec
                        .process_rows
                        .into_iter()
                        .filter_map(|row| remap.processes().get(row as usize).copied())
                        .collect();
                    rec.thread_rows = rec
                        .thread_rows
                        .into_iter()
                        .filter_map(|row| remap.threads().get(row as usize).copied())
                        .collect();
                    records.push(rec);
                }
            } else {
                let mut process_rows = remap.processes().to_vec();
                process_rows.sort_unstable();
                process_rows.dedup();
                let mut thread_rows = remap.threads().to_vec();
                thread_rows.sort_unstable();
                thread_rows.dedup();
                records.push(RunRecord {
                    index: next_index,
                    wall_ns: meta.wall_ns,
                    weight: profile.total_weight(),
                    sampled_cpu_ns: profile.sampled_cpu(),
                    counted_cpu_ns: profile.counted(),
                    samples: u64::try_from(profile.samples()).unwrap_or(u64::MAX),
                    exit_code: meta.exit_code,
                    signal: meta.signal,
                    interrupted: meta.interrupted,
                    included: true,
                    cycles: profile
                        .setting(pmu_keys::CYCLES)
                        .and_then(|v| v.parse::<u64>().ok()),
                    instructions: profile
                        .setting(pmu_keys::INSTRUCTIONS)
                        .and_then(|v| v.parse::<u64>().ok()),
                    process_rows,
                    thread_rows,
                });
                next_index = next_index.saturating_add(1);
            }
        }

        let profiles: Vec<&Self> = runs.iter().map(|&(p, _)| p).collect();

        for key in [
            pmu_keys::CYCLES,
            pmu_keys::INSTRUCTIONS,
            pmu_keys::BRANCHES,
            pmu_keys::BRANCH_MISSES,
            pmu_keys::CACHE_REFERENCES,
            pmu_keys::CACHE_MISSES,
        ] {
            let mut sum = 0_u64;
            let mut found = false;
            for profile in &profiles {
                if let Some(value) = profile.setting(key).and_then(|v| v.parse::<u64>().ok()) {
                    sum = sum.saturating_add(value);
                    found = true;
                }
            }
            if found {
                builder.setting(key, &sum.to_string());
            }
        }

        for key in [
            pmu_keys::TOPDOWN_RETIRING,
            pmu_keys::TOPDOWN_BAD_SPECULATION,
            pmu_keys::TOPDOWN_FRONTEND_BOUND,
            pmu_keys::TOPDOWN_BACKEND_BOUND,
            pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND,
            pmu_keys::TOPDOWN_BACKEND_CPU_BOUND,
            pmu_keys::TOPDOWN_SMT_CONTENTION,
        ] {
            let mut weighted = 0.0_f64;
            let mut total_weight = 0.0_f64;
            for profile in &profiles {
                let Some(pct) = profile.setting(key).and_then(|v| v.parse::<f64>().ok()) else {
                    continue;
                };
                let weight = profile
                    .setting(pmu_keys::CYCLES)
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&c| c > 0)
                    .unwrap_or_else(|| profile.total_weight().max(1))
                    as f64;
                weighted = pct.mul_add(weight, weighted);
                total_weight += weight;
            }
            if total_weight > 0.0 {
                builder.setting(key, &format!("{:.2}", weighted / total_weight));
            }
        }

        if let Some(min_ring) = profiles
            .iter()
            .filter_map(|p| {
                p.setting("ring pages")
                    .and_then(|v| v.parse::<usize>().ok())
            })
            .min()
        {
            builder.setting("ring pages", &min_ring.to_string());
        }

        let mut run_weights: Vec<u64> = Vec::with_capacity(profiles.len());
        for profile in &profiles {
            if let Some(existing) = profile.setting("run weights") {
                let parsed: Option<Vec<u64>> = existing
                    .split(',')
                    .filter(|part| !part.is_empty())
                    .map(|part| part.parse::<u64>().ok())
                    .collect();
                if let Some(weights) = parsed.filter(|w| !w.is_empty()) {
                    run_weights.extend(weights);
                    continue;
                }
            }
            run_weights.push(profile.total_weight());
        }
        let weights_text: String = run_weights
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        builder.setting("run weights", &weights_text);
        builder.setting("runs", &run_weights.len().to_string());

        let serialized = serde_json::Value::Array(records.iter().map(RunRecord::to_json).collect());
        if let Ok(records_json) = serde_json::to_string(&serialized) {
            builder.setting("run records", &records_json);
        }

        for (counter_key, per_run_key) in [
            (pmu_keys::CYCLES, "run cycles"),
            (pmu_keys::INSTRUCTIONS, "run instructions"),
        ] {
            let mut per_run: Vec<u64> = Vec::with_capacity(profiles.len());
            let mut all_present = true;
            for profile in &profiles {
                if let Some(existing) = profile.setting(per_run_key) {
                    let parsed: Option<Vec<u64>> = existing
                        .split(',')
                        .filter(|part| !part.is_empty())
                        .map(|part| part.parse::<u64>().ok())
                        .collect();
                    if let Some(values) = parsed.filter(|v| !v.is_empty()) {
                        per_run.extend(values);
                        continue;
                    }
                }
                if let Some(value) = profile
                    .setting(counter_key)
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    per_run.push(value);
                } else {
                    all_present = false;
                    break;
                }
            }
            if all_present && per_run.len() == run_weights.len() {
                let text: String = per_run
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                builder.setting(per_run_key, &text);
            }
        }

        let capture = builder.finish_read().map_err(|error| {
            ProfileFileError::Invalid(format!("the repeated runs do not merge: {error}"))
        })?;
        Ok(Self::from_capture(capture))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::records::{FrameKind, NONE};
    use crate::model::{Pid, Tid};

    #[test]
    fn segments_whose_weights_add_up_past_a_count_are_refused() {
        let directory =
            std::env::temp_dir().join(format!("microscope-segments-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        let frame = builder.frame(FrameKind::Native, NONE, 0x10, 0);
        let stack = builder.stack(&[frame]);
        builder.sample(thread, 1, u64::MAX / 2 + 1, stack, NONE);
        let half = Profile::from_capture(builder.finish());

        for _ in 0..2 {
            half.write_segment(&directory, Duration::from_secs(3600))
                .expect("a segment");
        }

        let read = Profile::read_segments(&directory);
        std::fs::remove_dir_all(&directory).expect("remove the directory");
        assert!(
            matches!(read, Err(ProfileFileError::Invalid(_))),
            "the merged weight overflows"
        );
    }

    #[test]
    fn merge_runs_aggregates_samples_pmu_counters_and_weighted_topdown() {
        use super::super::pmu_keys;

        let make_run = |pid: u32, weight: u64, cycles: u64, insns: u64, ret: &str, ring: &str| {
            let mut builder = CaptureBuilder::new();
            let thread = builder.thread(Pid::new(pid), Tid::new(pid), 0);
            let frame = builder.frame(FrameKind::Native, NONE, 0x100, 0);
            let stack = builder.stack(&[frame]);
            builder.sample(thread, 10, weight, stack, NONE);
            builder.setting(pmu_keys::CYCLES, &cycles.to_string());
            builder.setting(pmu_keys::INSTRUCTIONS, &insns.to_string());
            builder.setting(pmu_keys::TOPDOWN_RETIRING, ret);
            builder.setting(pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, ret);
            builder.setting("ring pages", ring);
            Profile::from_capture(builder.finish())
        };

        let run1 = make_run(10, 1000, 1000, 2000, "20.00", "128");
        let run2 = make_run(11, 3000, 3000, 9000, "60.00", "64");

        let merged = Profile::merge_runs(&[run1, run2]).expect("merge runs");
        assert_eq!(merged.samples(), 2);
        assert_eq!(merged.total_weight(), 4000);
        assert_eq!(merged.setting("runs"), Some("2"));
        assert_eq!(merged.setting("run weights"), Some("1000,3000"));
        assert_eq!(merged.setting(pmu_keys::CYCLES), Some("4000"));
        assert_eq!(merged.setting(pmu_keys::INSTRUCTIONS), Some("11000"));
        assert_eq!(merged.setting(pmu_keys::TOPDOWN_RETIRING), Some("50.00"));
        assert_eq!(
            merged.setting(pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
            Some("50.00")
        );
        assert_eq!(merged.setting("ring pages"), Some("64"));
    }
}
