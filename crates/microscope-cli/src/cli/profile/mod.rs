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
use args::{EnvVar, Repeat};
#[cfg(test)]
use record::{
    debug_file_options, positive_duration, repeat_early_stop_note, should_show_ring_warning,
    zero_samples_warning,
};
#[cfg(test)]
use render::{render_report as report, stack_copy_hint};
#[cfg(test)]
use summary::{
    display_program, lost_records_note, pmu_diff_summary, pmu_summary, syscall_overhead_note,
};

#[cfg(test)]
mod tests;
