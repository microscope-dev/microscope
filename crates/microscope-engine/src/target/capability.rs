//! Exhaustive per-OS platform capability matrix, startup OS version validation,
//! and canonical unsupported-feature diagnostics.

use std::sync::Arc;

use crate::arch::{aarch64, debug_registers};
use crate::protocol::{WatchAccess, WatchpointCapabilities};
use crate::{Architecture, TargetDescription, TargetOs};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Yes,
    Limited(&'static str),
    No(&'static str),
}

impl Support {
    #[must_use]
    pub const fn is_supported(self) -> bool {
        !matches!(self, Self::No(_))
    }

    #[must_use]
    pub const fn unsupported_reason(self) -> Option<&'static str> {
        match self {
            Self::No(reason) => Some(reason),
            Self::Yes | Self::Limited(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchTiming {
    /// Hardware watchpoint traps after the store has updated memory (x86-64 DR0–DR3).
    After,
    /// Hardware watchpoint traps before the store executes (ARM64 DBGWCR).
    Before,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardwareLayout {
    pub breakpoint_slots: u32,
    pub watchpoint_slots: u32,
    pub max_watch_slot_bytes: u64,
    pub shared_slots: bool,
    pub watch_timing: WatchTiming,
}

impl HardwareLayout {
    /// Exhaustive per-architecture hardware debug register layout.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "hardware breakpoint/watchpoint slot counts are <= 16"
    )]
    pub const fn for_arch(arch: Architecture) -> Self {
        match arch {
            Architecture::X86_64 => Self {
                breakpoint_slots: debug_registers::SLOT_COUNT as u32,
                watchpoint_slots: debug_registers::SLOT_COUNT as u32,
                max_watch_slot_bytes: debug_registers::MAX_SLOT_BYTES,
                shared_slots: true,
                watch_timing: WatchTiming::After,
            },
            Architecture::Aarch64 => Self {
                breakpoint_slots: aarch64::HARDWARE_BREAKPOINT_SLOTS as u32,
                watchpoint_slots: aarch64::HARDWARE_WATCHPOINT_SLOTS as u32,
                max_watch_slot_bytes: aarch64::MAX_WATCHPOINT_SLOT_BYTES,
                shared_slots: false,
                watch_timing: WatchTiming::Before,
            },
        }
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag represents an independent OS capability contract dimension"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub os: TargetOs,
    pub live_debug: Support,
    pub attach_by_pid: Support,
    pub disable_aslr: Support,
    pub syscall_catchpoints: Support,
    pub function_entry_sampling: Support,
    pub cpu_profiling: Support,
    pub hardware_pmu_cycles: Support,
    pub kernel_stacks: Support,
    pub syscall_counts: Support,
    pub syscall_calls: Support,
    pub syscall_default_on_record: bool,
    pub requires_allow_stopping_for_syscalls: bool,
    pub prod_preset_allows_sampling: bool,
    pub prod_preset_allows_syscalls: bool,
    pub fleet_agent: Support,
    pub kmsg_and_journald: Support,
    pub hardware_layout: HardwareLayout,
}

impl PlatformCapabilities {
    /// Exhaustive per-OS capability table (mechanically checked to contain no wildcard arm).
    #[must_use]
    pub const fn for_os(os: TargetOs) -> Self {
        match os {
            TargetOs::Linux => Self {
                os: TargetOs::Linux,
                live_debug: Support::Yes,
                attach_by_pid: Support::Yes,
                disable_aslr: Support::Yes,
                syscall_catchpoints: Support::Yes,
                function_entry_sampling: Support::Yes,
                cpu_profiling: Support::Yes,
                hardware_pmu_cycles: Support::Yes,
                kernel_stacks: Support::Yes,
                syscall_counts: Support::Yes,
                syscall_calls: Support::Yes,
                syscall_default_on_record: true,
                requires_allow_stopping_for_syscalls: true,
                prod_preset_allows_sampling: true,
                prod_preset_allows_syscalls: true,
                fleet_agent: Support::Yes,
                kmsg_and_journald: Support::Yes,
                hardware_layout: HardwareLayout::for_arch(Architecture::X86_64),
            },
            TargetOs::Macos => Self {
                os: TargetOs::Macos,
                live_debug: Support::Yes,
                attach_by_pid: Support::Limited(
                    "requires desktop authorization, sudo, or a get-task-allow target; blocked by SIP for Apple platform and hardened binaries",
                ),
                disable_aslr: Support::No(
                    "disabling ASLR at launch is not supported on macOS: _POSIX_SPAWN_DISABLE_ASLR is a private interface",
                ),
                syscall_catchpoints: Support::No(
                    "debugger syscall catchpoints are not supported on macOS: use `microscope syscalls` or `microscope record --syscalls calls` instead",
                ),
                function_entry_sampling: Support::No(
                    "function-entry hardware breakpoint sampling (`--event function:...`) is not supported on macOS: requires Linux perf_event_open",
                ),
                cpu_profiling: Support::Yes,
                hardware_pmu_cycles: Support::No(
                    "hardware PMU cycle sampling is not supported on macOS: requires private kperf/kpc interfaces",
                ),
                kernel_stacks: Support::No(
                    "kernel stack sampling is not supported on macOS: requires private kperf interfaces",
                ),
                syscall_counts: Support::No(
                    "--syscalls counts is not supported on macOS: low-overhead syscall counting requires Linux eBPF; use --syscalls calls (or --syscall-filter) instead",
                ),
                syscall_calls: Support::Limited(
                    "uses stub breakpoints on libsystem_kernel and dyld (~12–14 us per traced call; 0 ns when filtered out)",
                ),
                syscall_default_on_record: false,
                requires_allow_stopping_for_syscalls: false,
                prod_preset_allows_sampling: true,
                prod_preset_allows_syscalls: false,
                fleet_agent: Support::No(
                    "fleet agent is not supported on macOS: requires Linux eBPF, perf_event_open, and /proc",
                ),
                kmsg_and_journald: Support::No("kmsg and journald log sources are Linux-only"),
                hardware_layout: HardwareLayout::for_arch(Architecture::Aarch64),
            },
        }
    }

    /// Combines per-OS capabilities with per-architecture hardware debug register layout.
    #[must_use]
    pub const fn for_target(target: TargetDescription) -> Self {
        Self {
            hardware_layout: HardwareLayout::for_arch(target.architecture),
            ..Self::for_os(target.os)
        }
    }

    #[must_use]
    pub const fn host() -> Self {
        Self::for_target(crate::backend::HOST_TARGET)
    }

    #[must_use]
    pub fn watchpoint_capabilities(&self) -> WatchpointCapabilities {
        WatchpointCapabilities {
            slots: self.hardware_layout.watchpoint_slots,
            max_slot_bytes: self.hardware_layout.max_watch_slot_bytes,
            access: Arc::from([
                WatchAccess::Change,
                WatchAccess::Write,
                WatchAccess::ReadWrite,
            ]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacosVersionTier {
    /// Officially supported macOS 26 and 27.
    Supported,
    /// Best-effort macOS 15 or newer untested release outside 26–27 (startup warning).
    BestEffort { message: String },
    /// End-of-life macOS 14 or older (rejected upfront).
    Unsupported { message: String },
}

/// Classifies a macOS `kern.osproductversion` string (e.g. `"27.0.1"`, `"26.3"`, `"15.4"`, `"14.7"`).
#[must_use]
pub fn classify_macos_version(version: &str) -> MacosVersionTier {
    let trimmed = version.trim();
    let major = trimmed
        .split('.')
        .next()
        .and_then(|part| part.parse::<u32>().ok());
    match major {
        Some(26 | 27) => MacosVersionTier::Supported,
        Some(major) if major <= 14 => MacosVersionTier::Unsupported {
            message: format!(
                "macOS {trimmed} is not supported: microscope requires macOS 15 or newer (officially supported: macOS 26 and 27)"
            ),
        },
        Some(15) => MacosVersionTier::BestEffort {
            message: format!(
                "warning: macOS {trimmed} is best-effort only (officially supported and CI-tested: macOS 26 and 27)"
            ),
        },
        Some(_) => MacosVersionTier::BestEffort {
            message: format!(
                "warning: macOS {trimmed} is untested (officially supported: macOS 26 and 27)"
            ),
        },
        None => MacosVersionTier::BestEffort {
            message: format!(
                "warning: could not parse macOS version {trimmed:?} (officially supported: macOS 26 and 27)"
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_table_covers_every_os_and_matches_macos_contract() {
        let linux = PlatformCapabilities::for_os(TargetOs::Linux);
        assert!(linux.fleet_agent.is_supported());
        assert!(linux.syscall_counts.is_supported());
        assert!(linux.syscall_catchpoints.is_supported());
        assert!(linux.function_entry_sampling.is_supported());
        assert!(linux.syscall_default_on_record);
        assert_eq!(linux.hardware_layout.watch_timing, WatchTiming::After);

        let macos = PlatformCapabilities::for_os(TargetOs::Macos);
        assert!(macos.syscall_catchpoints.unsupported_reason().is_some());
        assert!(macos.function_entry_sampling.unsupported_reason().is_some());
        assert!(macos.disable_aslr.unsupported_reason().is_some());
        assert_eq!(
            macos.fleet_agent.unsupported_reason(),
            Some(
                "fleet agent is not supported on macOS: requires Linux eBPF, perf_event_open, and /proc"
            )
        );
        assert_eq!(
            macos.syscall_counts.unsupported_reason(),
            Some(
                "--syscalls counts is not supported on macOS: low-overhead syscall counting requires Linux eBPF; use --syscalls calls (or --syscall-filter) instead"
            )
        );
        assert!(!macos.syscall_default_on_record);
        assert!(!macos.requires_allow_stopping_for_syscalls);
        assert!(macos.prod_preset_allows_sampling);
        assert!(!macos.prod_preset_allows_syscalls);
        assert_eq!(macos.hardware_layout.breakpoint_slots, 6);
        assert_eq!(macos.hardware_layout.watchpoint_slots, 4);
        assert_eq!(macos.hardware_layout.watch_timing, WatchTiming::Before);
    }

    #[test]
    fn macos_version_tiers_match_support_policy() {
        assert_eq!(
            classify_macos_version("27.0.1"),
            MacosVersionTier::Supported
        );
        assert_eq!(classify_macos_version("26.3"), MacosVersionTier::Supported);
        assert!(matches!(
            classify_macos_version("15.4.1"),
            MacosVersionTier::BestEffort { .. }
        ));
        assert!(matches!(
            classify_macos_version("28.0"),
            MacosVersionTier::BestEffort { .. }
        ));
        assert!(matches!(
            classify_macos_version("14.7.2"),
            MacosVersionTier::Unsupported { .. }
        ));
        assert!(matches!(
            classify_macos_version("13.6"),
            MacosVersionTier::Unsupported { .. }
        ));
    }
}
