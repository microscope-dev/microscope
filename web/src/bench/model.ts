import { isRecord } from "../api";

export type Verdict = "faster" | "slower" | "practically_equivalent" | "inconclusive" | "invalid";

export interface ExecutableIdentity {
  display_name?: string;
  command: string;
  resolved_path?: string;
  sha256?: string;
}

export interface PhaseFailure {
  phase: string;
  build: string;
  command: string;
  round?: number;
  invocation?: number;
  exit_code?: number;
  signal?: number;
  timed_out: boolean;
  detail: string;
}

export interface MetricSummary {
  unit: string;
  count: number;
  median: number;
  iqr: number;
  mad: number;
  q25: number;
  q75: number;
  min: number;
  max: number;
}

export interface ConfidenceInterval {
  low_pct: number;
  high_pct: number;
  nominal_level: number;
  achieved_coverage: number;
  method: string;
}

export interface SideMeasurement {
  wall_ns: number;
  cpu_ns?: number;
  cycles?: number;
  instructions?: number;
  exit_code?: number;
  signal?: number;
  timed_out: boolean;
  check_ok: boolean;
  failure_detail?: string;
}

export interface PairObservation {
  pair_index: number;
  order: "AB" | "BA";
  work_count: number;
  baseline: SideMeasurement;
  candidate: SideMeasurement;
  usable: boolean;
  paired_wall_pct_change?: number;
  exclusion_reason?: string;
}

export interface PairedComparisonStats {
  primary_metric: string;
  primary_unit: string;
  estimator: string;
  interval_method: string;
  threshold_pct: number;
  total_pairs: number;
  usable_pairs: number;
  invalid_pairs: number;
  ab_pairs: number;
  ba_pairs: number;
  baseline_wall?: MetricSummary;
  candidate_wall?: MetricSummary;
  baseline_cpu?: MetricSummary;
  candidate_cpu?: MetricSummary;
  baseline_cycles?: MetricSummary;
  candidate_cycles?: MetricSummary;
  baseline_instructions?: MetricSummary;
  candidate_instructions?: MetricSummary;
  baseline_ipc_median?: number;
  candidate_ipc_median?: number;
  pmu_unavailable_reason?: string;
  paired_wall_pct_median?: number;
  paired_wall_pct_iqr?: number;
  paired_wall_pct_ci?: ConfidenceInterval;
  verdict: Verdict;
  verdict_reason: string;
  outlier_removal: string;
}

export interface ProfileDeltaRow {
  function: string;
  base_name?: string;
  status: string;
  before_own_ns: number;
  after_own_ns: number;
  delta_own_ns: number;
  raw_before_own_ns: number;
  raw_after_own_ns: number;
  raw_delta_own_ns: number;
  share_before_pct: number;
  share_after_pct: number;
  sampled_estimate: boolean;
}

export interface ProfileExplanation {
  available: boolean;
  status: string;
  phase: string;
  failure?: PhaseFailure;
  baseline_profile?: string;
  candidate_profile?: string;
  unit: string;
  work_denominator: number;
  total_before_ns: number;
  total_after_ns: number;
  total_delta_ns: number;
  unmatched_symbols: number;
  note: string;
  top_changes: readonly ProfileDeltaRow[];
}

export interface CandidateBenchReport {
  candidate_index: number;
  candidate: ExecutableIdentity;
  stats: PairedComparisonStats;
  pairs: readonly PairObservation[];
  phase_failures?: readonly PhaseFailure[];
  profile_explanation?: ProfileExplanation;
}

export interface BenchEnvironmentMeta {
  cwd: string;
  shell?: string;
  input_file?: string;
  run_dir?: string;
  report_path?: string;
  requested_cpu?: string;
  effective_cpu?: string;
  cpu_model: string;
  os: string;
  kernel_release?: string;
  workload_equivalence: string;
  shared_args: readonly string[];
  work_count_per_pair_side: number;
  warmup_per_build: number;
}

export interface BenchReport {
  schema_version: number;
  reader_version: string;
  reader_build_id: string;
  baseline: ExecutableIdentity;
  environment: BenchEnvironmentMeta;
  phase_failures?: readonly PhaseFailure[];
  candidates: readonly CandidateBenchReport[];
  overall_verdict: Verdict;
  winner?: string;
  winner_note?: string;
}

export interface SweepParameter {
  name: string;
  values: readonly string[];
}

export interface BenchSweepCase {
  case_index: number;
  parameters: Record<string, string>;
  label: string;
  report: BenchReport;
}

export interface BenchSweepReport {
  schema_version: number;
  kind: "bench_sweep";
  reader_version: string;
  reader_build_id: string;
  parameters: readonly SweepParameter[];
  cases: readonly BenchSweepCase[];
  overall_verdict: Verdict;
  run_dir?: string;
  report_path?: string;
}

export type BenchArtifact =
  | { kind: "single"; report: BenchReport }
  | { kind: "sweep"; sweep: BenchSweepReport };

export interface DisasmInstruction {
  address: string;
  text: string;
  own: number;
  total: number;
  share_pct: number;
  file?: string;
  line?: number;
}

export interface DisasmSide {
  module: string;
  weight: number;
  instructions: readonly DisasmInstruction[];
}

export interface DisasmDiffResponse {
  symbol: string;
  base_symbol: string;
  before: DisasmSide | null;
  after: DisasmSide | null;
  before_error: string | null;
  after_error: string | null;
}

export function parseBenchArtifact(raw: unknown): BenchArtifact {
  if (!isRecord(raw)) {
    throw new Error("GET /api/bench returned an unexpected payload");
  }
  if (raw.kind === "bench_sweep" && Array.isArray(raw.cases)) {
    return { kind: "sweep", sweep: raw as unknown as BenchSweepReport };
  }
  if (Array.isArray(raw.candidates) && isRecord(raw.baseline)) {
    return { kind: "single", report: raw as unknown as BenchReport };
  }
  throw new Error("GET /api/bench did not contain a valid benchmark report");
}

export function displayIdentity(id: ExecutableIdentity): string {
  return id.display_name && id.display_name.length > 0 ? id.display_name : id.command;
}

export function verdictLabel(verdict: Verdict): string {
  switch (verdict) {
    case "faster":
      return "Faster";
    case "slower":
      return "Slower";
    case "practically_equivalent":
      return "Practically equivalent";
    case "inconclusive":
      return "Inconclusive";
    case "invalid":
      return "Invalid";
  }
}

export function formatNs(ns: number): string {
  if (!Number.isFinite(ns)) return "n/a";
  const abs = Math.abs(ns);
  if (abs === 0) return "0 ns";
  const sign = ns < 0 ? "-" : "";
  if (abs >= 1e9) return `${sign}${(abs / 1e9).toFixed(3)} s`;
  if (abs >= 1e6) return `${sign}${(abs / 1e6).toFixed(2)} ms`;
  if (abs >= 1e3) return `${sign}${(abs / 1e3).toFixed(1)} us`;
  if (abs >= 10) return `${sign}${abs.toFixed(1)} ns`;
  return `${sign}${abs.toFixed(3)} ns`;
}

export function formatSignedNs(ns: number): string {
  if (!Number.isFinite(ns)) return "n/a";
  if (ns === 0) return "+0 ns";
  return `${ns > 0 ? "+" : "-"}${formatNs(Math.abs(ns))}`;
}

export function formatSi(value: number): string {
  if (!Number.isFinite(value)) return "n/a";
  const abs = Math.abs(value);
  if (abs === 0) return "0";
  const sign = value < 0 ? "-" : "";
  if (abs >= 1e9) return `${sign}${(abs / 1e9).toFixed(2)}G`;
  if (abs >= 1e6) return `${sign}${(abs / 1e6).toFixed(1)}M`;
  if (abs >= 1e4) return `${sign}${(abs / 1e3).toFixed(1)}K`;
  if (abs >= 1e3) return `${sign}${(abs / 1e3).toFixed(2)}K`;
  return `${sign}${Math.round(abs)}`;
}

export function formatPct(pct: number, decimals = 2): string {
  if (!Number.isFinite(pct)) return "n/a";
  const sign = pct > 0 ? "+" : "";
  return `${sign}${pct.toFixed(decimals)}%`;
}

export function formatSpeedup(pct: number): { ratio: string; phrase: string } {
  const mult = 1 + pct / 100;
  if (!Number.isFinite(mult) || mult <= 0) {
    return { ratio: "", phrase: formatPct(pct) };
  }
  if (pct < -0.5) {
    const x = (1 / mult).toFixed(2);
    return { ratio: `${x}x`, phrase: `${x}x faster` };
  }
  if (pct > 0.5) {
    const x = mult.toFixed(2);
    return { ratio: `${x}x`, phrase: `${x}x slower` };
  }
  return { ratio: "1.00x", phrase: "essentially unchanged" };
}

export function formatEquivalence(code: string): { label: string; tone: "ok" | "err" | "muted" } {
  switch (code) {
    case "verified_by_stdout_sha256":
      return { label: "Output verified (SHA-256)", tone: "ok" };
    case "verified_by_validator":
      return { label: "Output verified (validator)", tone: "ok" };
    case "verified_by_stdout_sha256_and_validator":
      return { label: "Output verified (SHA-256 + validator)", tone: "ok" };
    case "verification_failed":
      return { label: "Output verification failed", tone: "err" };
    case "declared_work_count":
      return { label: "Declared work count", tone: "muted" };
    default:
      return { label: "Output unverified", tone: "muted" };
  }
}

const RAW_HEX_ADDR = /^0[xX][0-9a-fA-F]+$/u;

export function isDisassemblableSymbol(symbol: string): boolean {
  const trimmed = symbol.trim();
  if (trimmed.length === 0) return false;
  if (trimmed.startsWith("[") && trimmed.endsWith("]")) return false;
  if (trimmed.startsWith("<") && trimmed.endsWith(">")) return false;
  if (RAW_HEX_ADDR.test(trimmed)) return false;
  return true;
}

/**
 * Re-evaluates a candidate's verdict against an interactive practical threshold
 * percentage using the exact non-parametric CI bounds computed by the CLI.
 */
export function reevaluateVerdict(
  stats: PairedComparisonStats,
  thresholdPct: number,
  hasPhaseFailure: boolean,
): { verdict: Verdict; reason: string } {
  if (hasPhaseFailure || stats.invalid_pairs > 0) {
    return { verdict: "invalid", reason: stats.verdict_reason };
  }
  const ci = stats.paired_wall_pct_ci;
  if (!ci) {
    return {
      verdict: "inconclusive",
      reason: `only ${stats.usable_pairs} usable pairs (< 6 required for 95% confidence interval)`,
    };
  }
  const thresh = Math.max(0, Number.isFinite(thresholdPct) ? thresholdPct : stats.threshold_pct);
  const low = ci.low_pct;
  const high = ci.high_pct;
  if (high < -thresh) {
    return {
      verdict: "faster",
      reason: `95% interval [${low.toFixed(2)}%, ${high.toFixed(2)}%] lies entirely below -${thresh.toFixed(1)}% practical threshold`,
    };
  }
  if (low > thresh) {
    return {
      verdict: "slower",
      reason: `95% interval [${low.toFixed(2)}%, ${high.toFixed(2)}%] lies entirely above +${thresh.toFixed(1)}% practical threshold`,
    };
  }
  if (low >= -thresh && high <= thresh) {
    return {
      verdict: "practically_equivalent",
      reason: `95% interval [${low.toFixed(2)}%, ${high.toFixed(2)}%] lies entirely within +/-${thresh.toFixed(1)}% practical threshold`,
    };
  }
  return {
    verdict: "inconclusive",
    reason: `95% interval [${low.toFixed(2)}%, ${high.toFixed(2)}%] crosses +/-${thresh.toFixed(1)}% practical threshold`,
  };
}
