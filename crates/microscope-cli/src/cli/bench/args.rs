//! CLI arguments for `microscope bench`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use microscope_engine::profiler::CpuList;

use super::super::profile::duration;
use super::stats::{PairOrder, parse_order_list};

const BENCH_EXAMPLES: &str = "\
Examples:
  microscope bench ./before ./after -- --input fixture.bin
  microscope bench './my dir/before' './my dir/after' -- --input 'my fixture.bin'
  microscope bench ./before ./after -w 3 -r 30 --cpu 2 -n scalar -n avx2 -- --input fixture.bin
  microscope bench --shell './app --mode=old' './app --mode=new' -n old -n new
  microscope bench ./before ./after --check-output --profile -o bench.json --export-markdown bench.md -- --input fixture.bin
  microscope bench ./before ./after -L size=64,1024,65536 -- --size {size}
  microscope bench ./before ./after --profile --web
  microscope bench ./before ./after --tree --disassemble
  microscope bench show latest --tree --disassemble=hot_loop
  microscope bench show bench.json --threshold 5.0
  microscope bench ./before ./opt1 ./opt2 --json -- --input fixture.bin

Exit codes:
  0  completed with Faster or Practically equivalent verdict
  1  tool or setup failure (missing executable, unavailable CPU pin)
  2  invalid command line
  4  invalid measurement (crash, timeout, unexpected exit status, failed output check)
  5  inconclusive evidence (interval crosses threshold or too few usable pairs)
  6  measured regression (Slower verdict)";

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

/// Pair order specification: either an inline comma-separated `AB,BA,...` list
/// or a path to a prior `microscope bench --json` file to replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderSpec {
    Inline(Vec<PairOrder>),
    File(PathBuf),
}

impl std::str::FromStr for OrderSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--order must be an AB,BA,... sequence or a bench JSON path".to_owned());
        }
        if let Ok(list) = parse_order_list(trimmed) {
            return Ok(Self::Inline(list));
        }
        let path = PathBuf::from(trimmed);
        let looks_like_path = trimmed.contains(std::path::MAIN_SEPARATOR)
            || trimmed.contains('/')
            || path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            || path.exists();
        if looks_like_path {
            return Ok(Self::File(path));
        }
        // Surface the exact pair-order parse error (causes clap exit code 2).
        parse_order_list(trimmed).map(Self::Inline)
    }
}

/// Optional shell wrapper for benchmark target commands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ShellSpec {
    /// Execute targets directly via `execve` without shell evaluation (default).
    #[default]
    None,
    /// Execute target command strings via `/bin/sh -c`.
    Default,
    /// Execute target command strings via a custom shell executable and optional flags.
    Custom(Vec<String>),
}

impl ShellSpec {
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !matches!(self, Self::None)
    }

    #[must_use]
    pub fn describe(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Default => Some("sh".to_owned()),
            Self::Custom(parts) => Some(parts.join(" ")),
        }
    }
}

impl std::str::FromStr for ShellSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
            return Ok(Self::Default);
        }
        if trimmed.eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        let parts: Vec<String> = trimmed.split_whitespace().map(str::to_owned).collect();
        if parts.is_empty() {
            return Err("--shell cannot be empty".to_owned());
        }
        Ok(Self::Custom(parts))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTargetArg {
    pub command: String,
    pub display_name: Option<String>,
}

fn positive_duration(text: &str) -> Result<Duration, String> {
    let parsed = duration(text).map_err(|e| e.to_string())?;
    if parsed.is_zero() {
        return Err("must be greater than zero".to_owned());
    }
    Ok(parsed)
}

pub(super) fn non_negative_threshold(text: &str) -> Result<f64, String> {
    let value: f64 = text
        .parse()
        .map_err(|_| format!("invalid threshold {text:?}: expected a percentage number"))?;
    if !value.is_finite() || value < 0.0 || value >= 100.0 {
        return Err("threshold must be a finite percentage in [0, 100)".to_owned());
    }
    Ok(value)
}

#[derive(Debug, Clone, clap::Subcommand)]
pub enum BenchCommand {
    /// Re-render a saved benchmark report or re-evaluate its verdict with a
    /// different practical threshold without re-running benchmarks.
    Show(super::show::ShowArgs),
}

#[derive(Debug, Clone, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "clap CLI flag struct")]
#[command(after_help = BENCH_EXAMPLES, args_conflicts_with_subcommands = true)]
pub struct BenchArgs {
    #[command(subcommand)]
    pub subcommand: Option<BenchCommand>,

    /// Executables (or shell snippets when `--shell` is set) to compare: the
    /// first is the baseline, followed by one or more candidates. Executed
    /// directly without shell evaluation unless `--shell` is set; pass shared
    /// arguments after `--`.
    #[arg(value_name = "TARGET", help_heading = "Targets")]
    pub targets: Vec<String>,

    /// Explicit baseline executable (optional; defaults to the first positional
    /// TARGET). Executed directly without shell evaluation unless `--shell` is set.
    #[arg(
        long,
        alias = "baseline",
        value_name = "PROGRAM",
        help_heading = "Targets"
    )]
    pub base: Option<String>,

    /// Backwards-compatible explicit candidate executable (repeatable; prefer
    /// positional TARGETs).
    #[arg(long, value_name = "PROGRAM", hide = true)]
    pub candidate: Vec<String>,

    /// Friendly display name for each target in order (repeatable, e.g.
    /// `-n scalar -n avx2`).
    #[arg(
        short = 'n',
        long = "name",
        alias = "command-name",
        value_name = "NAME",
        help_heading = "Targets"
    )]
    pub names: Vec<String>,

    /// Shared arguments passed verbatim to every target after `--` (no implicit
    /// shell splitting or glob expansion).
    #[arg(last = true, value_name = "ARG", help_heading = "Targets")]
    pub args: Vec<String>,

    /// Run each target through a shell (`sh -c` when passed without a value,
    /// `--shell=none` to disable, or `--shell=bash` / `--shell='bash --norc'`).
    /// Disabled by default so executable paths run directly without shell
    /// evaluation.
    #[arg(
        short = 'S',
        long,
        value_name = "SHELL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "default",
        help_heading = "Targets"
    )]
    pub shell: Option<ShellSpec>,

    /// Parameter sweep `NAME=V1,V2,...` substituted for `{NAME}` across targets,
    /// shared arguments, hooks, env values, and `--input` (repeatable for
    /// Cartesian product sweeps producing a paired speedup matrix).
    #[arg(
        short = 'L',
        long = "param",
        value_name = "NAME=V1,V2,...",
        help_heading = "Sweep"
    )]
    pub params: Vec<super::sweep::SweepParam>,

    /// Warmup executions per build before measured pairs begin (default: 3;
    /// configurable via `[bench].warmup`).
    #[arg(short = 'w', long, value_name = "N", help_heading = "Measurement")]
    pub warmup: Option<u32>,

    /// Number of paired executions to measure in balanced AB/BA order
    /// (default: 30; configurable via `[bench].repeat`).
    #[arg(
        short = 'r',
        long,
        alias = "runs",
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..),
        help_heading = "Measurement"
    )]
    pub repeat: Option<u32>,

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

    /// Explicit pair order (`AB,BA,...`) or path to a prior `bench --json` file
    /// whose recorded pair order should be replayed.
    #[arg(long, value_name = "ORDER|FILE", help_heading = "Measurement")]
    pub order: Option<OrderSpec>,

    /// Backwards-compatible alias for `--order <FILE>`.
    #[arg(
        long = "replay-order",
        value_name = "FILE",
        conflicts_with = "order",
        hide = true
    )]
    pub replay_order: Option<PathBuf>,

    /// Seed for balanced random AB/BA pair order shuffling.
    #[arg(long, value_name = "SEED", help_heading = "Measurement")]
    pub seed: Option<u64>,

    /// Practical equivalence threshold percentage (default: 2.0%; configurable
    /// via `[bench].threshold`). A 95% interval entirely below -THRESHOLD is
    /// Faster, entirely above +THRESHOLD is Slower, and entirely within
    /// [-THRESHOLD, +THRESHOLD] is Practically equivalent.
    #[arg(
        long,
        value_name = "PERCENT",
        value_parser = non_negative_threshold,
        help_heading = "Statistics"
    )]
    pub threshold: Option<f64>,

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
    /// `MICROSCOPE_BENCH_OUTPUT_FILE`, `MICROSCOPE_BENCH_ROLE`,
    /// `MICROSCOPE_BENCH_INVOCATION`, and `MICROSCOPE_BENCH_EXIT_CODE`.
    /// Non-zero exit marks the pair invalid.
    #[arg(long, value_name = "CMD", help_heading = "Validation")]
    pub validator: Option<String>,

    /// Optional declared work units completed per invocation (marks workload
    /// size in metadata and scales profile explanations per unit of work).
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Metadata"
    )]
    pub work: Option<u64>,

    /// Optional human-readable workload label recorded in output metadata.
    #[arg(long = "workload-label", value_name = "LABEL", hide = true)]
    pub workload_label: Option<String>,

    /// Working directory for all benchmarked targets.
    #[arg(long, value_name = "DIR", help_heading = "Environment")]
    pub cwd: Option<PathBuf>,

    /// File piped to stdin of every benchmarked invocation (re-opened from
    /// byte 0 on each run).
    #[arg(long, value_name = "FILE", help_heading = "Environment")]
    pub input: Option<PathBuf>,

    /// Shell command executed once before calibration and warmups begin
    /// (outside all timing).
    #[arg(short = 's', long, value_name = "CMD", help_heading = "Lifecycle")]
    pub setup: Option<String>,

    /// Shell command executed before every invocation of baseline and candidate
    /// (outside the wall-clock timer). Receives `MICROSCOPE_BENCH_PHASE` and
    /// `MICROSCOPE_BENCH_ROLE`.
    #[arg(short = 'p', long, value_name = "CMD", help_heading = "Lifecycle")]
    pub prepare: Option<String>,

    /// Shell command executed once after all measurements and follow-up
    /// profiles complete (runs even when pairs fail).
    #[arg(short = 'c', long, value_name = "CMD", help_heading = "Lifecycle")]
    pub cleanup: Option<String>,

    /// Environment variable `KEY=VALUE` applied to all targets (repeatable).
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

    /// After timing completes, record separate follow-up CPU profiles of baseline
    /// and each candidate to explain where time changed. Optionally pass a
    /// directory (`--profile=DIR`) to save `.usprof` files there. Profiled runs
    /// never enter the timing samples.
    #[arg(
        long,
        value_name = "DIR",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        help_heading = "Diagnosis"
    )]
    pub profile: Option<String>,

    /// Backwards-compatible alias for `--profile=DIR`.
    #[arg(long = "profile-dir", value_name = "DIR", hide = true)]
    pub profile_dir: Option<PathBuf>,

    /// Include a hierarchical call-tree diff (terminal equivalent of a
    /// flamegraph diff) from the follow-up profiles. Implies `--profile`.
    #[arg(long, help_heading = "Diagnosis")]
    pub tree: bool,

    /// Include an annotated disassembly diff from the follow-up profiles.
    /// Omit `=SYMBOL` to automatically disassemble the top changed function.
    /// Implies `--profile`.
    #[arg(
        long,
        value_name = "SYMBOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        help_heading = "Diagnosis"
    )]
    pub disassemble: Option<String>,

    /// Print full calibration breakdown, CI methodology, and environment
    /// diagnostics in text output.
    #[arg(short = 'v', long, help_heading = "Output")]
    pub verbose: bool,

    /// Print full machine-readable results (including raw pair observations) as
    /// JSON to stdout.
    #[arg(long, help_heading = "Output")]
    pub json: bool,

    /// Write full machine-readable JSON results to FILE while still printing
    /// the human-readable report to stdout.
    #[arg(
        short = 'o',
        long = "output",
        value_name = "FILE",
        help_heading = "Output"
    )]
    pub output: Option<PathBuf>,

    /// Write a Markdown summary table (suitable for PR descriptions) to FILE.
    #[arg(long = "export-markdown", value_name = "FILE", help_heading = "Output")]
    pub export_markdown: Option<PathBuf>,

    #[command(flatten)]
    pub web: crate::web::WebOptArgs,

    #[command(flatten)]
    pub settings: crate::args::SettingsArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

impl BenchArgs {
    /// Resolves baseline and candidate targets from positional `TARGET`s and/or
    /// explicit `--base` / `--candidate` flags, paired with `-n/--name` labels.
    pub fn resolve_targets(&self) -> Result<(ResolvedTargetArg, Vec<ResolvedTargetArg>), String> {
        let mut all_candidates = Vec::new();
        let baseline_cmd = if let Some(explicit) = &self.base {
            all_candidates.extend(self.targets.iter().cloned());
            all_candidates.extend(self.candidate.iter().cloned());
            explicit.clone()
        } else {
            let mut pos = self.targets.iter();
            let Some(first) = pos.next() else {
                return Err(
                    "expected a baseline and at least one candidate (for example: `microscope bench ./before ./after -- [ARGS...]`)"
                        .to_owned(),
                );
            };
            all_candidates.extend(pos.cloned());
            all_candidates.extend(self.candidate.iter().cloned());
            first.clone()
        };

        if all_candidates.is_empty() {
            return Err(
                "expected at least one candidate to compare against the baseline (for example: `microscope bench ./before ./after`)"
                    .to_owned(),
            );
        }

        let total_targets = 1 + all_candidates.len();
        if self.names.len() > total_targets {
            return Err(format!(
                "received {} --name value(s) for only {total_targets} target(s)",
                self.names.len()
            ));
        }

        let baseline = ResolvedTargetArg {
            command: baseline_cmd,
            display_name: self.names.first().cloned(),
        };
        let candidates = all_candidates
            .into_iter()
            .enumerate()
            .map(|(idx, command)| ResolvedTargetArg {
                command,
                display_name: self.names.get(idx + 1).cloned(),
            })
            .collect();
        Ok((baseline, candidates))
    }

    #[must_use]
    pub const fn profile_enabled(&self) -> bool {
        self.profile.is_some()
            || self.profile_dir.is_some()
            || self.tree
            || self.disassemble.is_some()
    }

    #[must_use]
    pub fn render_options(&self) -> super::export::RenderOptions<'_> {
        super::export::RenderOptions {
            verbose: self.verbose,
            tree: self.tree,
            disassemble: self.disassemble.as_deref(),
        }
    }

    #[must_use]
    pub fn explicit_profile_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.profile_dir {
            return Some(dir.clone());
        }
        self.profile
            .as_ref()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    }
}
