mod args;
mod calls;
pub(super) mod json;
mod record;
mod render;
mod repl;
pub(super) mod report;
mod summary;

pub use args::{RecordArgs, ReportArgs, SymbolizeArgs};
pub(super) use record::duration;
pub use record::{run_record, run_symbolize};
pub use render::run_report;
pub use repl::Profiling;

#[cfg(test)]
use args::EnvVar;
#[cfg(test)]
use record::{positive_duration, should_show_ring_warning, zero_samples_warning};
#[cfg(test)]
use render::{render_report as report, stack_copy_hint};
#[cfg(test)]
use summary::{
    display_program, lost_records_note, pmu_diff_summary, pmu_summary, syscall_overhead_note,
};

#[cfg(test)]
mod tests;
