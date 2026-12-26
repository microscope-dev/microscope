//! Sampling precision types and kernel PMU negotiation (`ibs_op`, `precise_ip`).
//!
//! Probes the highest supported sampling precision for hardware PMU events on
//! Linux — AMD `ibs_op` (when exposed and permitted with `swfilt` for user-only
//! filtering) and descending `precise_ip` (`3 -> 2 -> 1 -> 0`, or from 2 for a
//! pinned event) — while keeping invalid precision levels unrepresentable.

use nix::libc;

pub use crate::target::perf_types::{PreciseLevel, RegistersAt, SamplingPrecision};

use super::sys;

/// Which `perf_event_attr` config word a sysfs `format/*` entry targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigField {
    Config,
    Config1,
    Config2,
}

/// Parsed AMD `ibs_op` PMU metadata from `/sys/bus/event_source/devices/ibs_op/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IbsOpConfig {
    pub pmu_type: u32,
    pub swfilt: Option<(ConfigField, u32)>,
}

/// Parses a sysfs PMU format bit specification like `config:19`, `config1:0-11`, or `config2:0`.
#[must_use]
pub fn parse_format_bit(text: &str) -> Option<(ConfigField, u32)> {
    let trimmed = text.trim();
    let (field, rest) = if let Some(rest) = trimmed.strip_prefix("config:") {
        (ConfigField::Config, rest)
    } else if let Some(rest) = trimmed.strip_prefix("config1:") {
        (ConfigField::Config1, rest)
    } else {
        (ConfigField::Config2, trimmed.strip_prefix("config2:")?)
    };
    let bit = rest.split('-').next()?.parse::<u32>().ok()?;
    (bit < 64).then_some((field, bit))
}

/// Reads `/sys/bus/event_source/devices/ibs_op/` if exposed by the kernel.
#[must_use]
pub fn detect_ibs_op() -> Option<IbsOpConfig> {
    let pmu_type = std::fs::read_to_string("/sys/bus/event_source/devices/ibs_op/type")
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    let swfilt = std::fs::read_to_string("/sys/bus/event_source/devices/ibs_op/format/swfilt")
        .ok()
        .and_then(|text| parse_format_bit(&text));
    Some(IbsOpConfig { pmu_type, swfilt })
}

/// Which moment this processor's precise samples have their registers from.
#[must_use]
pub fn registers_at() -> RegistersAt {
    // Only Intel's driver names itself.
    ["cpu", "cpu_core"]
        .iter()
        .find_map(|pmu| {
            std::fs::read_to_string(format!("/sys/bus/event_source/devices/{pmu}/caps/pmu_name"))
                .ok()
        })
        .map_or(RegistersAt::Interrupt, |name| registers_of(name.trim()))
}

/// Adaptive PEBS, from Ice Lake and Tremont on, records registers with the
/// instruction. No later processor will lack it, so the list of those that do is whole.
fn registers_of(pmu: &str) -> RegistersAt {
    const WITHOUT: [&str; 15] = [
        "core",
        "core2",
        "nehalem",
        "westmere",
        "sandybridge",
        "ivybridge",
        "haswell",
        "broadwell",
        "skylake",
        "bonnell",
        "silvermont",
        "goldmont",
        "goldmont_plus",
        "knights-landing",
        "",
    ];
    if WITHOUT.contains(&pmu) {
        RegistersAt::Interrupt
    } else {
        RegistersAt::Instruction
    }
}

/// Returns true when a `perf_event_open` error indicates an unsupported or busy
/// precision level that should step down to a lower precision candidate.
#[must_use]
pub fn is_fallback_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::EINVAL | libc::ENOENT | libc::EBUSY | libc::EACCES)
    )
}

/// Returns true when a `perf_event_open` error on hardware `cycles` indicates
/// missing permissions or unavailable hardware PMU (e.g. restricted
/// `perf_event_paranoid`, containers, or VMs without a vPMU) and opportunistic
/// CPU profiling should fall back to software `cpu-clock`.
#[must_use]
pub fn is_hardware_fallback_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::ENOENT | libc::EOPNOTSUPP | libc::ENODEV)
    )
}

/// Probes precision candidates for hardware `cycles` with `probe`, stepping
/// down through `AmdIbs` -> `PreciseIp(3..=1)` -> `Imprecise` and returning
/// the baseline error if no candidate can be opened.
pub fn probe_hardware_cycles_with<F>(
    base_attr: sys::Attr,
    ibs: Option<IbsOpConfig>,
    mut probe: F,
) -> std::io::Result<SamplingPrecision>
where
    F: FnMut(&sys::Attr) -> std::io::Result<()>,
{
    let all = candidates(base_attr, ibs);
    let last_index = all.len().saturating_sub(1);
    for (index, &(candidate, precision)) in all.iter().enumerate() {
        match probe(&candidate) {
            Ok(()) => return Ok(precision),
            Err(error)
                if index < last_index
                    && (is_fallback_error(&error) || is_hardware_fallback_error(&error)) => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
}

/// Builds the ordered precision candidate list (highest precision first, ending
/// with the baseline imprecise/software/exact attr) for `attr`.
#[must_use]
pub fn candidates(
    attr: sys::Attr,
    ibs: Option<IbsOpConfig>,
) -> Vec<(sys::Attr, SamplingPrecision)> {
    if attr.kind == sys::TYPE_BREAKPOINT {
        return vec![(attr, SamplingPrecision::Exact)];
    }
    if attr.kind == sys::TYPE_SOFTWARE {
        let precision = if attr.config == sys::COUNT_SW_CPU_CLOCK {
            SamplingPrecision::SoftwareClock
        } else {
            SamplingPrecision::Imprecise
        };
        return vec![(attr, precision)];
    }
    if attr.kind != sys::TYPE_HARDWARE && attr.kind != sys::TYPE_RAW {
        return vec![(attr, SamplingPrecision::Imprecise)];
    }

    let mut list = Vec::with_capacity(5);

    // On AMD CPUs with `ibs_op` exposed, try IBS Op for `cycles` (`config = 0`
    // counts cycles; setting `cnt_ctl` would count dispatched micro-ops instead).
    // IBS refuses `EXCLUDE_HV`, and rejects `EXCLUDE_KERNEL` unless `swfilt`
    // (typically `config2:0`) is set.
    if attr.kind == sys::TYPE_HARDWARE
        && attr.config == sys::COUNT_HW_CPU_CYCLES
        && let Some(ibs) = ibs
    {
        let exclude_kernel = (attr.flags & sys::flag::EXCLUDE_KERNEL) != 0;
        let can_filter = !exclude_kernel || ibs.swfilt.is_some();
        if can_filter {
            let mut ibs_attr = attr;
            ibs_attr.kind = ibs.pmu_type;
            ibs_attr.config = 0;
            ibs_attr.sample_type |= sys::sample::RAW;
            // IBS has one counter, which nothing else we open wants. Pinned, it would be
            // kept from every other profiler of the program.
            ibs_attr.flags &=
                !(sys::flag::PRECISE_IP_MASK | sys::flag::EXCLUDE_HV | sys::flag::PINNED);
            if exclude_kernel && let Some((field, bit)) = ibs.swfilt {
                ibs_attr.set_config_bit(field, bit);
            }
            list.push((ibs_attr, SamplingPrecision::AmdIbs));
        }
    }

    let pinned = attr.flags & sys::flag::PINNED != 0;
    for level in [PreciseLevel::Three, PreciseLevel::Two, PreciseLevel::One] {
        // Intel has one counter for the highest level, so like IBS it must be shared. The
        // next level also names the exact instruction, and takes any counter.
        if pinned && level == PreciseLevel::Three {
            continue;
        }

        let mut candidate = attr;
        candidate.flags = (candidate.flags & !sys::flag::PRECISE_IP_MASK)
            | (level.raw() << sys::flag::PRECISE_IP_SHIFT);
        list.push((candidate, SamplingPrecision::PreciseIp(level)));
    }

    list.push((attr, SamplingPrecision::Imprecise));
    list
}

/// Probes `candidates` against a single CPU to find the starting index of the
/// highest supported precision level, returning all remaining candidates from
/// that point down so multi-CPU ring opening can still step down if another
/// CPU (e.g., hybrid Intel E-core) refuses the probed level.
pub fn probe_candidates_with<F>(
    all: Vec<(sys::Attr, SamplingPrecision)>,
    mut probe: F,
) -> Vec<(sys::Attr, SamplingPrecision)>
where
    F: FnMut(&sys::Attr) -> std::io::Result<()>,
{
    if all.len() <= 1 {
        return all;
    }

    for (index, &(candidate, precision)) in all.iter().enumerate() {
        if index + 1 == all.len() {
            return vec![(candidate, precision)];
        }
        match probe(&candidate) {
            Ok(()) => return all.into_iter().skip(index).collect(),
            Err(error) if is_fallback_error(&error) => {}
            Err(_) => {
                // Non-precision error (e.g. ESRCH/EPERM on the task): return
                // only the baseline candidate so the caller surfaces the error.
                return all.into_iter().last().into_iter().collect();
            }
        }
    }
    all
}

/// Probes precision candidates for `attr` on `first_cpu`, returning candidates
/// from the highest probed precision down to the baseline.
pub fn probe_candidates(
    attr: sys::Attr,
    pid: i32,
    first_cpu: Option<u32>,
) -> Vec<(sys::Attr, SamplingPrecision)> {
    let all = candidates(attr, detect_ibs_op());
    let Some(cpu) = first_cpu.and_then(|c| i32::try_from(c).ok()) else {
        return all.into_iter().last().into_iter().collect();
    };
    probe_candidates_with(all, |candidate| sys::open(candidate, pid, cpu).map(|_| ()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sysfs_format_bits_across_config_words() {
        assert_eq!(
            parse_format_bit("config:19\n"),
            Some((ConfigField::Config, 19))
        );
        assert_eq!(
            parse_format_bit("config1:0-11"),
            Some((ConfigField::Config1, 0))
        );
        assert_eq!(
            parse_format_bit("config2:0\n"),
            Some((ConfigField::Config2, 0))
        );
        assert_eq!(parse_format_bit("config2:64"), None);
        assert_eq!(parse_format_bit("other:0"), None);
        assert_eq!(parse_format_bit(""), None);
    }

    #[test]
    fn intels_registers_come_with_the_instruction_from_ice_lake_on() {
        for pmu in ["skylake", "haswell", "goldmont_plus"] {
            assert_eq!(registers_of(pmu), RegistersAt::Interrupt, "{pmu}");
        }
        for pmu in ["icelake", "sapphire_rapids", "alderlake_hybrid", "Tremont"] {
            assert_eq!(registers_of(pmu), RegistersAt::Instruction, "{pmu}");
        }
    }

    #[test]
    fn sampling_precision_round_trips_setting_strings() {
        let all = [
            SamplingPrecision::Imprecise,
            SamplingPrecision::SoftwareClock,
            SamplingPrecision::PreciseIp(PreciseLevel::One),
            SamplingPrecision::PreciseIp(PreciseLevel::Two),
            SamplingPrecision::PreciseIp(PreciseLevel::Three),
            SamplingPrecision::AmdIbs,
            SamplingPrecision::Exact,
        ];
        for precision in all {
            let text = precision.as_setting();
            assert_eq!(SamplingPrecision::parse_setting(text), Some(precision));
            assert_eq!(text.parse::<SamplingPrecision>(), Ok(precision));
            assert_eq!(precision.to_string(), text);
        }
        assert_eq!(SamplingPrecision::parse_setting("precise_ip=0"), None);
        assert_eq!(SamplingPrecision::parse_setting("unknown"), None);
    }

    #[test]
    fn ibs_candidate_uses_config2_swfilt_clears_exclude_hv_and_keeps_cycles_config_zero() {
        let base = sys::Attr {
            kind: sys::TYPE_HARDWARE,
            config: sys::COUNT_HW_CPU_CYCLES,
            flags: sys::flag::EXCLUDE_KERNEL | sys::flag::EXCLUDE_HV,
            ..sys::Attr::default()
        };
        let ibs = IbsOpConfig {
            pmu_type: 11,
            swfilt: Some((ConfigField::Config2, 0)),
        };
        let list = candidates(base, Some(ibs));
        assert_eq!(list.len(), 5);
        let &(ibs_attr, precision) = list.first().expect("ibs candidate");
        assert_eq!(precision, SamplingPrecision::AmdIbs);
        assert_eq!(ibs_attr.kind, 11);
        assert_eq!(ibs_attr.config, 0, "cnt_ctl must stay 0 to sample cycles");
        assert_ne!(
            ibs_attr.sample_type & sys::sample::RAW,
            0,
            "ibs_op must request PERF_SAMPLE_RAW for stall latency attribution"
        );
        assert_eq!(
            ibs_attr.bp_len, 1,
            "swfilt config2:0 must be set in bp_len/config2"
        );
        assert_eq!(ibs_attr.flags & sys::flag::EXCLUDE_HV, 0);
        assert_ne!(ibs_attr.flags & sys::flag::EXCLUDE_KERNEL, 0);

        // A pinned event leaves the counters there is only one of to be shared.
        let pinned = sys::Attr {
            flags: base.flags | sys::flag::PINNED,
            ..base
        };
        assert_eq!(
            candidates(pinned, Some(ibs))
                .iter()
                .map(|(attr, precision)| (*precision, attr.flags & sys::flag::PINNED != 0))
                .collect::<Vec<_>>(),
            [
                (SamplingPrecision::AmdIbs, false),
                (SamplingPrecision::PreciseIp(PreciseLevel::Two), true),
                (SamplingPrecision::PreciseIp(PreciseLevel::One), true),
                (SamplingPrecision::Imprecise, true),
            ]
        );

        // Without swfilt, EXCLUDE_KERNEL skips IBS entirely.
        let no_swfilt = IbsOpConfig {
            pmu_type: 11,
            swfilt: None,
        };
        let list_no_swfilt = candidates(base, Some(no_swfilt));
        assert_eq!(list_no_swfilt.len(), 4);
        assert_eq!(
            list_no_swfilt.first().map(|(_, p)| *p),
            Some(SamplingPrecision::PreciseIp(PreciseLevel::Three))
        );
    }

    #[test]
    fn probe_descends_through_fallback_errors_and_handles_software_and_breakpoints() {
        let base = sys::Attr {
            kind: sys::TYPE_HARDWARE,
            config: sys::COUNT_HW_CPU_CYCLES,
            ..sys::Attr::default()
        };
        let ibs = IbsOpConfig {
            pmu_type: 11,
            swfilt: Some((ConfigField::Config2, 0)),
        };
        let list = candidates(base, Some(ibs));

        let mut seen = Vec::new();
        let kept = probe_candidates_with(list, |attr| {
            let level = (attr.flags & sys::flag::PRECISE_IP_MASK) >> sys::flag::PRECISE_IP_SHIFT;
            seen.push((attr.kind, level));
            if attr.kind == sys::TYPE_HARDWARE && level == 2 {
                Ok(())
            } else {
                Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            }
        });
        assert_eq!(
            seen,
            vec![(11, 0), (sys::TYPE_HARDWARE, 3), (sys::TYPE_HARDWARE, 2)]
        );
        assert_eq!(
            kept.iter().map(|(_, p)| *p).collect::<Vec<_>>(),
            vec![
                SamplingPrecision::PreciseIp(PreciseLevel::Two),
                SamplingPrecision::PreciseIp(PreciseLevel::One),
                SamplingPrecision::Imprecise,
            ]
        );

        let clock = sys::Attr {
            kind: sys::TYPE_SOFTWARE,
            config: sys::COUNT_SW_CPU_CLOCK,
            ..sys::Attr::default()
        };
        assert_eq!(
            candidates(clock, None)
                .iter()
                .map(|(_, p)| *p)
                .collect::<Vec<_>>(),
            vec![SamplingPrecision::SoftwareClock]
        );

        let bp = sys::Attr {
            kind: sys::TYPE_BREAKPOINT,
            ..sys::Attr::default()
        };
        assert_eq!(
            candidates(bp, None)
                .iter()
                .map(|(_, p)| *p)
                .collect::<Vec<_>>(),
            vec![SamplingPrecision::Exact]
        );
    }

    #[test]
    fn probe_hardware_cycles_steps_down_and_reports_fallback_errors() {
        let base = sys::Attr {
            kind: sys::TYPE_HARDWARE,
            config: sys::COUNT_HW_CPU_CYCLES,
            flags: sys::flag::EXCLUDE_KERNEL | sys::flag::EXCLUDE_HV,
            ..sys::Attr::default()
        };
        let ibs = IbsOpConfig {
            pmu_type: 11,
            swfilt: Some((ConfigField::Config2, 0)),
        };

        assert_eq!(
            probe_hardware_cycles_with(base, Some(ibs), |_| Ok(())).expect("ibs ok"),
            SamplingPrecision::AmdIbs
        );

        let stepped = probe_hardware_cycles_with(base, Some(ibs), |attr| {
            let level = (attr.flags & sys::flag::PRECISE_IP_MASK) >> sys::flag::PRECISE_IP_SHIFT;
            if attr.kind == sys::TYPE_HARDWARE && level == 0 {
                Ok(())
            } else {
                Err(std::io::Error::from_raw_os_error(libc::EACCES))
            }
        })
        .expect("baseline ok");
        assert_eq!(stepped, SamplingPrecision::Imprecise);

        for errno in [
            libc::EACCES,
            libc::EPERM,
            libc::ENOENT,
            libc::EOPNOTSUPP,
            libc::ENODEV,
        ] {
            let err = probe_hardware_cycles_with(base, Some(ibs), |_| {
                Err(std::io::Error::from_raw_os_error(errno))
            })
            .expect_err("all candidates denied");
            assert_eq!(err.raw_os_error(), Some(errno));
            assert!(is_hardware_fallback_error(&err));
        }
    }
}
