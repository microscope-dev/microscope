pub mod aliases;
pub mod diff;
pub mod inspect;
pub mod kernel;
pub mod keys;
mod lanes;
pub mod metric;
pub mod query;
pub mod recorded_syscalls;
pub mod symbol_norm;
#[cfg(test)]
mod tests;
pub mod zones;

pub use aliases::{
    SETTING_KEY as SYMBOL_ALIASES_SETTING, SymbolAliasGroup, merge_symbol_aliases,
    parse_symbol_aliases, parse_symbol_aliases_str,
};
pub use diff::{DiffCost, DiffTree, Side, diff_costs, diff_trees};
pub use inspect::{InspectedCommand, InspectedModule, InspectedProcess, Inspection};
pub use kernel::{KernelLane, kernel_active_threads, kernel_lanes};
pub use keys::{Granularity, KeyKind, Keys, KeysIndex, address_name, module_basename};
pub use metric::{Metric, MetricScale};
pub use query::{
    CallTree, Cost, Costs, FrameMeta, Lanes, Look, OffCpuLane, Query, Source, StackStep, Transform,
    ZoneScope, aggregate, density, density_lanes, filter_callee_to_caller, filter_stack_frames,
    functions, off_cpu, off_cpu_lanes, syscalls,
};
pub use recorded_syscalls::{RecordedEvent, RecordedSyscalls, SyscallFrame, SyscallPlace};

pub use zones::{
    ChosenZones, PlotBin, PlotSeries, ZoneAt, ZoneBlock, ZoneStats, plot_series, sites_named,
    zone_blocks, zone_stats,
};

fn index(position: usize) -> u32 {
    let index = u32::try_from(position);
    debug_assert!(
        index.is_ok(),
        "a capture's tables are indexed by u32, not {position}"
    );
    index.unwrap_or(u32::MAX)
}
