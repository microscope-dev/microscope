//! Recording option resolution and platform capability checks.

use crate::target::capability::PlatformCapabilities;
use crate::target::perf_types::SamplingPrecision;

use super::super::syscall_trace::SyscallLevel;
use super::super::{
    KernelStacks, ProfileEvent, RecordError, RecordOptions, SampleSource, Stopping, Walk,
};

/// Advisory note emitted while resolving recording options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecordNote {
    /// Default unprivileged recording turned syscalls off without BPF privileges.
    SyscallsUnavailable {
        why: String,
        needs_capabilities: bool,
    },
    /// Syscalls could not run alongside stopping snapshots without BPF privileges.
    SyscallsBesideSnapshots { why: String },
    /// Syscalls fell back to ptrace because `--allow-stopping` was enabled.
    SyscallsPtrace { why: String },
    /// Syscalls on macOS use stub breakpoints on `libsystem_kernel` and `dyld`.
    SyscallsBreakpoints,
    /// Opportunistic hardware `cycles` fell back to software `cpu-clock`.
    CyclesFallback { why: String },
    /// The kernel allows fewer samples a second than were asked for.
    RateLimited { asked: u32, limit: u32 },
}

impl RecordNote {
    #[must_use]
    pub const fn is_unprivileged_default_fallback(&self) -> bool {
        matches!(self, Self::SyscallsUnavailable { .. })
    }
}

impl std::fmt::Display for RecordNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SyscallsUnavailable {
                why,
                needs_capabilities: true,
            } => {
                let cmd = crate::backend::syscall_engines::bpf::setcap_command();
                if cmd.is_empty() {
                    write!(
                        f,
                        "system calls not recorded ({why}); use --allow-stopping or --syscalls off"
                    )
                } else {
                    write!(
                        f,
                        "system calls not recorded ({why}); run `{cmd}` or use --allow-stopping or --syscalls off"
                    )
                }
            }
            Self::SyscallsUnavailable {
                why,
                needs_capabilities: false,
            } => write!(
                f,
                "system calls not recorded ({why}); use --allow-stopping or --syscalls off"
            ),
            Self::SyscallsBesideSnapshots { why } => write!(
                f,
                "system calls not recorded ({why}); use --syscalls off to silence"
            ),
            Self::SyscallsPtrace { why } => write!(
                f,
                "system calls are traced with ptrace, which stops the program at each call: {why}"
            ),
            Self::SyscallsBreakpoints => write!(
                f,
                "system calls are traced via stub breakpoints (~45-50 us per traced call; use --syscall-filter to leave untraced calls at zero overhead; SIGKILL of microscope will terminate the target)"
            ),
            Self::CyclesFallback { why } => f.write_str(why),
            Self::RateLimited { asked, limit } => write!(
                f,
                "sampling at {limit} Hz, not {asked}: capped below kernel.perf_event_max_sample_rate to avoid throttling"
            ),
        }
    }
}

impl RecordOptions {
    pub fn resolve(&mut self) -> Result<Vec<RecordNote>, RecordError> {
        self.resolve_for(&PlatformCapabilities::host())
    }

    pub fn resolve_for(
        &mut self,
        caps: &PlatformCapabilities,
    ) -> Result<Vec<RecordNote>, RecordError> {
        match caps.os {
            crate::TargetOs::Linux => self.resolve_linux(caps),
            crate::TargetOs::Macos => self.resolve_macos(caps),
        }
    }

    fn resolve_linux(
        &mut self,
        caps: &PlatformCapabilities,
    ) -> Result<Vec<RecordNote>, RecordError> {
        let mut notes = Vec::new();
        let untraceable = self.snapshots_stop()
            && !matches!(
                self.syscalls.level,
                SyscallLevel::Off | SyscallLevel::Sampled
            )
            && crate::backend::syscall_engines::bpf::Probe::read()
                .missing()
                .is_some();
        if untraceable {
            let why = BESIDE_SNAPSHOTS;
            if self.syscalls.asked {
                return Err(RecordError::Syscalls(format!(
                    "system calls need the BPF engine here: {why}; drop --snapshots or --syscalls"
                )));
            }
            self.syscalls.level = SyscallLevel::Off;
            self.syscalls.unavailable = Some(why.to_owned());
            notes.push(RecordNote::SyscallsBesideSnapshots {
                why: why.to_owned(),
            });
        } else if let Some(note) = self
            .syscalls
            .resolve_for(caps, self.stopping)
            .map_err(RecordError::Syscalls)?
        {
            notes.push(note);
        }

        if self.kernel_stacks == KernelStacks::IfAble {
            let allow = !matches!(self.source, SampleSource::Function { .. })
                && crate::backend::bpf::sampler::unwalkable().is_none()
                && crate::backend::perf::can_sample_kernel();
            self.kernel_stacks = if allow {
                KernelStacks::Always
            } else {
                KernelStacks::Off
            };
        }
        if self.kernel_stacks.enabled()
            && self.fallback_to_clock
            && let SampleSource::Event {
                event: ProfileEvent::Cycles,
                period: None,
                rate,
            } = self.source
        {
            self.source = SampleSource::Clock { rate };
            self.fallback_to_clock = false;
        }

        if self.walk == Walk::IfAble
            && !self.kernel_stacks.enabled()
            && let Some(why) = crate::backend::bpf::sampler::unwalkable()
        {
            self.walk = Walk::Unable(why);
        }

        let first_cpu = self
            .cpus
            .as_ref()
            .and_then(|cpus| cpus.as_slice().first().copied());
        if let Some(note) = self.resolve_cycles_fallback_with(|kernel| {
            crate::backend::perf::probe_hardware_cycles(kernel, first_cpu)
        }) {
            notes.push(note);
        }
        notes.extend(self.limit_rate(crate::backend::perf::max_sample_rate()));

        Ok(notes)
    }

    /// Lowers the sampling rate when it exceeds a safe headroom ceiling (80%)
    /// below `kernel.perf_event_max_sample_rate`, preventing dynamic kernel
    /// interrupt throttling (`PERF_RECORD_THROTTLE`) right at the ceiling.
    ///
    /// Fault events count every occurrence rather than sampling by frequency,
    /// and explicit `--period` configurations bypass frequency throttling.
    pub(super) fn limit_rate(&mut self, limit: Option<u32>) -> Option<RecordNote> {
        let rate = match &mut self.source {
            SampleSource::Clock { rate } => rate,
            SampleSource::Event {
                event,
                period: None,
                rate,
            } if !event.is_fault() => rate,
            _ => return None,
        };

        let safe_ceiling = limit.map(|max_rate| {
            u32::try_from((u64::from(max_rate) * 4 / 5).max(1)).unwrap_or(u32::MAX)
        });
        let limit = safe_ceiling.filter(|ceiling| ceiling < rate)?;
        let asked = std::mem::replace(rate, limit);
        Some(RecordNote::RateLimited { asked, limit })
    }

    fn resolve_macos(
        &mut self,
        caps: &PlatformCapabilities,
    ) -> Result<Vec<RecordNote>, RecordError> {
        let mut notes = Vec::new();
        if self.kernel_stacks == KernelStacks::Always {
            return Err(RecordError::Unsupported(
                caps.kernel_stacks
                    .unsupported_reason()
                    .unwrap_or("kernel stack sampling is not supported on macOS")
                    .to_owned(),
            ));
        }
        self.kernel_stacks = KernelStacks::Off;

        if matches!(self.source, SampleSource::Function { .. })
            && let Some(reason) = caps.function_entry_sampling.unsupported_reason()
        {
            return Err(RecordError::Unsupported(reason.to_owned()));
        }

        if self.budget.is_some()
            && self.syscalls.level != SyscallLevel::Off
            && !caps.prod_preset_allows_syscalls
        {
            if self.syscalls.asked {
                return Err(RecordError::Syscalls(
                    "--syscalls is not supported with --preset prod on macOS: stub breakpoints pause threads on traced calls; drop --syscalls or use --preset dev"
                        .to_owned(),
                ));
            }
            self.syscalls.level = SyscallLevel::Off;
        }

        if let Some(note) = self
            .syscalls
            .resolve_for(caps, self.stopping)
            .map_err(RecordError::Syscalls)?
        {
            notes.push(note);
        }

        // macOS supports userspace interpreter stack walking (Python, and later
        // V8/Go) directly inside `SamplerSession` without Linux eBPF.

        match self.source {
            SampleSource::Event {
                event: ProfileEvent::Cycles,
                rate,
                ..
            } if !caps.hardware_pmu_cycles.is_supported() => {
                if self.fallback_to_clock {
                    // Default recording on macOS uses software cpu-clock; do not
                    // emit a hardware PMU warning unless the user explicitly
                    // requested `--event cycles`.
                    self.source = SampleSource::Clock { rate };
                    self.fallback_to_clock = false;
                } else {
                    let reason = caps
                        .hardware_pmu_cycles
                        .unsupported_reason()
                        .unwrap_or("hardware PMU cycle sampling is not supported on macOS");
                    return Err(RecordError::Unsupported(reason.to_owned()));
                }
            }
            SampleSource::Event { event, .. }
                if event != ProfileEvent::CpuClock && !caps.hardware_pmu_cycles.is_supported() =>
            {
                return Err(RecordError::Unsupported(format!(
                    "--event {} is not supported on macOS: requires private kperf/kpc interfaces; use --event cpu-clock",
                    event.name()
                )));
            }
            _ => {}
        }

        Ok(notes)
    }

    pub(crate) fn resolve_cycles_fallback_with<F>(&mut self, probe: F) -> Option<RecordNote>
    where
        F: FnOnce(bool) -> std::io::Result<SamplingPrecision>,
    {
        if !self.fallback_to_clock {
            return None;
        }
        let SampleSource::Event {
            event: ProfileEvent::Cycles,
            period,
            rate,
        } = self.source
        else {
            return None;
        };
        match probe(self.kernel_stacks.enabled()) {
            Err(error) if crate::backend::perf::is_hardware_fallback_error(&error) => {
                let detail = crate::backend::hardware_cycles_error_detail(&error);
                let why = format!(
                    "hardware cycles unavailable ({detail}); fell back to cpu-clock (software-clock)"
                );
                self.source = SampleSource::Clock { rate };
                self.fallback_to_clock = false;
                self.cycles_fallback_reason = Some(why.clone());
                Some(RecordNote::CyclesFallback { why })
            }
            Ok(SamplingPrecision::AmdIbs) if period.is_none() => {
                self.source = SampleSource::Clock { rate };
                self.fallback_to_clock = false;
                None
            }
            Ok(_) | Err(_) => {
                self.fallback_to_clock = false;
                None
            }
        }
    }

    #[must_use]
    pub fn snapshots_stop(&self) -> bool {
        self.snapshots.is_some() && self.stopping == Stopping::Allowed
    }
}

const BESIDE_SNAPSHOTS: &str = "without the BPF privileges only ptrace could trace them, and ptrace \
     cannot share the program with snapshots that stop it";
