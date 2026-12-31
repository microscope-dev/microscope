//! CLI arguments for `microscope bench`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use microscope_engine::profiler::CpuList;

use super::super::profile::duration;

const BENCH_EXAMPLES: &str = "\
Examples:
  microscope bench --baseline ./before --candidate ./after -- --input fixture.bin
  microscope bench --baseline './my dir/before' --candidate './my dir/after' -- --input 'my fixture.bin'
  microscope bench --baseline ./before --candidate ./after --warmup 3 --repeat 30 --cpu 2 -- --input fixture.bin
  microscope bench --baseline ./before --candidate ./after --check-output --profile -- --input fixture.bin
  microscope bench --baseline ./before --candidate ./opt1 --candidate ./opt2 --json -- --input fixture.bin

Exit codes:
  0  completed with Faster or Practically equivalent verdict
  1  tool or setup failure (missing executable, unavailable CPU pin)
  2  invalid command line
  4  invalid measurement (crash, timeout, unexpected exit status, failed output check)
  5  inconclusive evidence (interval crosses threshold or too few usable pairs)
  6  measured regression (Slower verdict)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairOrderList(pub Vec<super::stats::PairOrder>);

impl std::str::FromStr for PairOrderList {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        super::stats::parse_order_list(raw).map(Self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchEnvVar {
    pub key: OsString,
    pub value: OsString,
}

impl std::str::FromStr for BenchEnvVar {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (key, value) = crate::args::parse_environment_variable(raw)?;
        Ok(Self { key, value })
    }
}

fn positive_duration(text: &str) -> Result<Duration, String> {
    let parsed = duration(text).map_err(|e| e.to_string())?;
    if parsed.is_zero() {
        return Err("must be greater than zero".to_owned());
    }
    Ok(parsed)
}

fn non_negative_threshold(text: &str) -> Result<f64, String> {
    let value: f64 = text
        .parse()
        .map_err(|_| format!("invalid threshold {text:?}: expected a percentage number"))?;
    if !value.is_finite() || value < 0.0 || value >= 100.0 {
        return Err("threshold must be a finite percentage in [0, 100)".to_owned());
    }
    Ok(value)
}

#[derive(Debug, clap::Args)]
#[command(after_help = BENCH_EXAMPLES)]
pub struct BenchArgs {
    /// Path to (or PATH-resolved name of) the baseline executable. Executed
    /// directly without shell evaluation; pass shared arguments after `--`.
    #[arg(long, value_name = "PROGRAM", help_heading = "Targets")]
    pub baseline: String,

    /// Path to (or PATH-resolved name of) a candidate executable. Executed
    /// directly without shell evaluation; repeat `--candidate` to compare
    /// multiple candidates against the same baseline and pass shared arguments
    /// after `--`.
    #[arg(
        long,
        value_name = "PROGRAM",
        required = true,
        help_heading = "Targets"
    )]
    pub candidate: Vec<String>,

    /// Shared arguments passed verbatim to both baseline and candidate after
    /// `--` (no implicit shell splitting or glob expansion).
    #[arg(last = true, value_name = "ARG", help_heading = "Targets")]
    pub args: Vec<String>,

    /// Warmup executions per build before measured pairs begin.
    #[arg(
        long,
        value_name = "N",
        default_value_t = 3,
        help_heading = "Measurement"
    )]
    pub warmup: u32,

    /// Number of paired executions to measure (balanced AB/BA order).
    #[arg(
        long,
        value_name = "N",
        default_value_t = 30,
        value_parser = clap::value_parser!(u32).range(1..),
        help_heading = "Measurement"
    )]
    pub repeat: u32,

    /// Pin benchmarked processes to these CPUs (e.g. `2` or `0,2`). Fails before
    /// measuring if the requested CPUs are unavailable or rejected by cpuset.
    #[arg(long, value_name = "CPUS", help_heading = "Measurement")]
    pub cpu: Option<CpuList>,

    /// Minimum sample duration per side of a pair (e.g. `100ms`). Calibrates a
    /// shared repeat count outside the timed comparison when a single process
    /// invocation finishes faster than DURATION.
    #[arg(
        long = "min-duration",
        value_name = "DURATION",
        value_parser = positive_duration,
        help_heading = "Measurement"
    )]
    pub min_duration: Option<Duration>,

    /// Practical equivalence threshold percentage (default: 2.0%). A 95%
    /// interval entirely below -THRESHOLD is Faster, entirely above +THRESHOLD
    /// is Slower, and entirely within [-THRESHOLD, +THRESHOLD] is Practically
    /// equivalent.
    #[arg(
        long,
        value_name = "PERCENT",
        default_value_t = 2.0,
        value_parser = non_negative_threshold,
        help_heading = "Statistics"
    )]
    pub threshold: f64,

    /// Per-execution timeout (e.g. `30s`). Timed-out executions mark the pair
    /// invalid and prevent a speedup verdict.
    #[arg(
        long,
        value_name = "DURATION",
        value_parser = positive_duration,
        help_heading = "Validation"
    )]
    pub timeout: Option<Duration>,

    /// Compare SHA-256 checksums of baseline and candidate stdout in every pair.
    /// Mismatches mark the pair invalid and prevent a speedup verdict.
    #[arg(long = "check-output", help_heading = "Validation")]
    pub check_output: bool,

    /// Shell command run after each execution to validate output. Receives
    /// `MICROSCOPE_BENCH_OUTPUT_FILE`, `MICROSCOPE_BENCH_ROLE`, and
    /// `MICROSCOPE_BENCH_EXIT_CODE`. Non-zero exit marks the pair invalid.
    #[arg(long, value_name = "CMD", help_heading = "Validation")]
    pub validator: Option<String>,

    /// Optional human-readable workload label recorded in output metadata.
    #[arg(
        long = "workload-label",
        value_name = "LABEL",
        help_heading = "Metadata"
    )]
    pub workload_label: Option<String>,

    /// Optional declared work units completed per invocation (marks workload
    /// size in metadata and scales profile explanations per unit of work).
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Metadata"
    )]
    pub work: Option<u64>,

    /// Working directory for both baseline and candidate.
    #[arg(long, value_name = "DIR", help_heading = "Environment")]
    pub cwd: Option<PathBuf>,

    /// Environment variable `KEY=VALUE` applied to both baseline and candidate (repeatable).
    #[arg(long, value_name = "KEY=VALUE", help_heading = "Environment")]
    pub env: Vec<BenchEnvVar>,

    /// Environment variable `KEY=VALUE` applied only to baseline (repeatable).
    #[arg(
        long = "baseline-env",
        value_name = "KEY=VALUE",
        help_heading = "Environment"
    )]
    pub baseline_env: Vec<BenchEnvVar>,

    /// Environment variable `KEY=VALUE` applied only to candidates (repeatable).
    #[arg(
        long = "candidate-env",
        value_name = "KEY=VALUE",
        help_heading = "Environment"
    )]
    pub candidate_env: Vec<BenchEnvVar>,

    /// Explicit comma-separated pair order (`AB,BA,...`) to replay a recorded sequence.
    #[arg(
        long,
        value_name = "ORDER",
        conflicts_with = "replay_order",
        help_heading = "Measurement"
    )]
    pub order: Option<PairOrderList>,

    /// Path to a prior `microscope bench --json` file whose pair order should be replayed.
    #[arg(
        long = "replay-order",
        value_name = "FILE",
        help_heading = "Measurement"
    )]
    pub replay_order: Option<PathBuf>,

    /// Seed for balanced random AB/BA pair order shuffling.
    #[arg(long, value_name = "SEED", help_heading = "Measurement")]
    pub seed: Option<u64>,

    /// After timing completes, record separate follow-up CPU profiles of baseline
    /// and each candidate to explain where time changed. Profiled runs never
    /// enter the timing samples.
    #[arg(long, help_heading = "Diagnosis")]
    pub profile: bool,

    /// Directory to save follow-up `.usprof` recordings when `--profile` is set.
    #[arg(
        long = "profile-dir",
        value_name = "DIR",
        requires = "profile",
        help_heading = "Diagnosis"
    )]
    pub profile_dir: Option<PathBuf>,

    /// Print full machine-readable results (including raw pair observations) as JSON.
    #[arg(long, help_heading = "Output")]
    pub json: bool,

    #[command(flatten)]
    pub settings: crate::args::SettingsArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}
