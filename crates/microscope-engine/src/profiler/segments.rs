use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Profile, ProfileFileError, ReadProfile};
use crate::capture::CaptureBuilder;

const EXTENSION: &str = "usprof";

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

    /// Merge multiple independent recordings (such as `--repeat` or
    /// `--repeat` runs) into a single aggregate profile, summing additive
    /// PMU hardware counters and cycle-weighting `TopDown` L1 percentages.
    #[expect(
        clippy::cast_precision_loss,
        reason = "TopDown L1 cycle-weighted averages need no more precision than f64's"
    )]
    pub fn merge_runs(profiles: &[Self]) -> Result<Self, ProfileFileError> {
        use super::pmu_keys;

        let Some((first, rest)) = profiles.split_first() else {
            return Err(ProfileFileError::Invalid(
                "cannot merge zero profiles".to_owned(),
            ));
        };
        if rest.is_empty() {
            return Ok(first.clone());
        }

        let mut builder = CaptureBuilder::new();
        for profile in profiles {
            builder.absorb(&profile.capture);
        }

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
            for profile in profiles {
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
            for profile in profiles {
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
        for profile in profiles {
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

        for (counter_key, per_run_key) in [
            (pmu_keys::CYCLES, "run cycles"),
            (pmu_keys::INSTRUCTIONS, "run instructions"),
        ] {
            let mut per_run: Vec<u64> = Vec::with_capacity(profiles.len());
            let mut all_present = true;
            for profile in profiles {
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
