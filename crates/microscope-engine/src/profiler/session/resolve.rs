//! Recording option resolution and platform capability checks.

use crate::target::capability::PlatformCapabilities;

use super::super::syscall_trace::SyscallLevel;
use super::super::{ProfileEvent, RecordError, RecordOptions, SampleSource, Stopping, Walk};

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
            #[cfg(target_os = "linux")]
            Self::SyscallsUnavailable {
                why,
                needs_capabilities: true,
            } => write!(
                f,
                "system calls not recorded ({why}); run `{}` or use --allow-stopping or --syscalls off",
                crate::backend::syscall_engines::bpf::setcap_command()
            ),
            #[cfg(not(target_os = "linux"))]
            Self::SyscallsUnavailable {
                why,
                needs_capabilities: true,
            } => write!(
                f,
                "system calls not recorded ({why}); use --allow-stopping or --syscalls off"
            ),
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
                "system calls are traced via stub breakpoints (~12-14 us per traced call; use --syscall-filter to leave untraced calls at zero overhead; SIGKILL of microscope will terminate the target)"
            ),
            Self::CyclesFallback { why } => f.write_str(why),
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
        if caps.os == crate::TargetOs::Macos {
            return self.resolve_macos(caps);
        }
        #[cfg(target_os = "linux")]
        {
            self.resolve_linux(caps)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = caps;
            Ok(Vec::new())
        }
    }

    #[cfg(target_os = "linux")]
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

        if self.walk == Walk::IfAble
            && !self.kernel_stacks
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

        Ok(notes)
    }

    fn resolve_macos(
        &mut self,
        caps: &PlatformCapabilities,
    ) -> Result<Vec<RecordNote>, RecordError> {
        let mut notes = Vec::new();
        if self.kernel_stacks {
            return Err(RecordError::Unsupported(
                caps.kernel_stacks
                    .unsupported_reason()
                    .unwrap_or("kernel stack sampling is not supported on macOS")
                    .to_owned(),
            ));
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

        match self.walk {
            Walk::IfAble => {
                self.walk =
                    Walk::Unable("BPF interpreter stack walking requires Linux eBPF".into());
            }
            Walk::Always => {
                return Err(RecordError::Unsupported(
                    "BPF interpreter stack walking is not supported on macOS: requires Linux eBPF"
                        .to_owned(),
                ));
            }
            Walk::Never | Walk::Unable(_) => {}
        }

        match self.source {
            SampleSource::Event {
                event: ProfileEvent::Cycles,
                rate,
                ..
            } if !caps.hardware_pmu_cycles.is_supported() => {
                let reason = caps
                    .hardware_pmu_cycles
                    .unsupported_reason()
                    .unwrap_or("hardware PMU cycle sampling is not supported on macOS");
                if self.fallback_to_clock {
                    let why = format!("{reason}; fell back to cpu-clock (software-clock)");
                    self.source = SampleSource::Clock { rate };
                    self.fallback_to_clock = false;
                    self.cycles_fallback_reason = Some(why.clone());
                    notes.push(RecordNote::CyclesFallback { why });
                } else {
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

    #[cfg(target_os = "linux")]
    pub(crate) fn resolve_cycles_fallback_with<F>(&mut self, probe: F) -> Option<RecordNote>
    where
        F: FnOnce(bool) -> std::io::Result<crate::target::perf_types::SamplingPrecision>,
    {
        if !self.fallback_to_clock {
            return None;
        }
        let SampleSource::Event {
            event: ProfileEvent::Cycles,
            rate,
            ..
        } = self.source
        else {
            return None;
        };
        match probe(self.kernel_stacks) {
            Err(error) if crate::backend::perf::is_hardware_fallback_error(&error) => {
                let detail = match error.raw_os_error() {
                    Some(nix::libc::EACCES | nix::libc::EPERM) => {
                        let paranoid =
                            std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                                .map_or_else(|_| "unknown".to_owned(), |t| t.trim().to_owned());
                        format!("{error}; perf_event_paranoid is {paranoid}")
                    }
                    _ => error.to_string(),
                };
                let why = format!(
                    "hardware cycles unavailable ({detail}); fell back to cpu-clock (software-clock)"
                );
                self.source = SampleSource::Clock { rate };
                self.fallback_to_clock = false;
                self.cycles_fallback_reason = Some(why.clone());
                Some(RecordNote::CyclesFallback { why })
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

#[cfg(target_os = "linux")]
const BESIDE_SNAPSHOTS: &str = "without the BPF privileges only ptrace could trace them, and ptrace \
     cannot share the program with snapshots that stop it";
