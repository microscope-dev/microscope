import { describe, expect, test } from "vitest";

import {
  displayIdentity,
  formatEquivalence,
  formatNs,
  formatPct,
  formatSi,
  formatSignedNs,
  formatSpeedup,
  isDisassemblableSymbol,
  parseBenchArtifact,
  reevaluateVerdict,
  type PairedComparisonStats,
} from "../src/bench/model";
import { buildTimeAxis } from "../src/bench/PairedChart";

function statsWithCi(
  low: number,
  high: number,
  usable = 10,
  invalid = 0,
  withCi = true,
): PairedComparisonStats {
  return {
    primary_metric: "wall time per completed process",
    primary_unit: "nanoseconds",
    estimator: "median",
    interval_method: "exact_binomial_sign_test_95",
    threshold_pct: 2.0,
    total_pairs: usable + invalid,
    usable_pairs: usable,
    invalid_pairs: invalid,
    ab_pairs: Math.ceil(usable / 2),
    ba_pairs: Math.floor(usable / 2),
    paired_wall_pct_median: (low + high) / 2,
    ...(withCi
      ? {
          paired_wall_pct_ci: {
            low_pct: low,
            high_pct: high,
            nominal_level: 0.95,
            achieved_coverage: 0.9785,
            method: "exact_binomial_sign_test_95",
          },
        }
      : {}),
    verdict: "faster",
    verdict_reason: "synthetic",
    outlier_removal: "none",
  };
}

describe("bench model", () => {
  test("reevaluateVerdict matches exact threshold boundaries, missing CI, and invalidation", () => {
    const faster = statsWithCi(-12.0, -8.0);
    expect(reevaluateVerdict(faster, 2.0, false).verdict).toBe("faster");
    // Exact boundary high === -threshold is not strictly below -> inconclusive.
    expect(reevaluateVerdict(faster, 8.0, false).verdict).toBe("inconclusive");
    expect(reevaluateVerdict(faster, 12.0, false).verdict).toBe("practically_equivalent");
    expect(reevaluateVerdict(faster, 2.0, true).verdict).toBe("invalid");

    const slower = statsWithCi(6.0, 14.0);
    expect(reevaluateVerdict(slower, 2.0, false).verdict).toBe("slower");
    expect(reevaluateVerdict(slower, 6.0, false).verdict).toBe("inconclusive");
    expect(reevaluateVerdict(slower, 14.0, false).verdict).toBe("practically_equivalent");

    // 0 usable + 0 invalid pairs without phase failure matches Rust -> inconclusive.
    const empty = statsWithCi(0, 0, 0, 0, false);
    expect(reevaluateVerdict(empty, 2.0, false).verdict).toBe("inconclusive");

    // < 6 pairs (no CI) -> inconclusive.
    const tooFew = statsWithCi(-10, -5, 4, 0, false);
    expect(reevaluateVerdict(tooFew, 2.0, false).verdict).toBe("inconclusive");

    const broken = statsWithCi(-12.0, -8.0, 9, 1);
    expect(reevaluateVerdict(broken, 2.0, false).verdict).toBe("invalid");
  });

  test("parseBenchArtifact distinguishes single reports, sweeps, and rejects invalid payloads", () => {
    const single = parseBenchArtifact({
      schema_version: 1,
      reader_version: "0.1.0",
      reader_build_id: "test",
      baseline: { command: "./before", display_name: "before" },
      environment: {
        cwd: ".",
        cpu_model: "x86",
        os: "linux",
        workload_equivalence: "unverified",
        shared_args: [],
        work_count_per_pair_side: 1,
        warmup_per_build: 0,
      },
      candidates: [],
      overall_verdict: "inconclusive",
    });
    expect(single.kind).toBe("single");

    const sweep = parseBenchArtifact({
      schema_version: 1,
      kind: "bench_sweep",
      reader_version: "0.1.0",
      reader_build_id: "test",
      parameters: [{ name: "size", values: ["64", "1024"] }],
      cases: [],
      overall_verdict: "faster",
    });
    expect(sweep.kind).toBe("sweep");

    for (const bad of [null, 42, "str", [], {}, { kind: "bench_sweep" }, { baseline: {} }]) {
      expect(() => parseBenchArtifact(bad)).toThrow();
    }
  });

  test("formats durations, SI counts, percentages, speedups, equivalence codes, and symbols", () => {
    expect(formatNs(0)).toBe("0 ns");
    expect(formatNs(Number.NaN)).toBe("n/a");
    expect(formatNs(2.5)).toBe("2.500 ns");
    expect(formatNs(-540)).toBe("-540.0 ns");
    expect(formatNs(42_500)).toBe("42.5 us");
    expect(formatNs(12_340_000)).toBe("12.34 ms");
    expect(formatNs(2_500_000_000)).toBe("2.500 s");

    expect(formatSignedNs(0)).toBe("+0 ns");
    expect(formatSignedNs(-1_500_000)).toBe("-1.50 ms");
    expect(formatSignedNs(500_000)).toBe("+500.0 us");

    expect(formatSi(0)).toBe("0");
    expect(formatSi(Number.POSITIVE_INFINITY)).toBe("n/a");
    expect(formatSi(-850)).toBe("-850");
    expect(formatSi(4_200)).toBe("4.20K");
    expect(formatSi(18_300)).toBe("18.3K");
    expect(formatSi(170_700_000)).toBe("170.7M");
    expect(formatSi(1_041_647_671)).toBe("1.04G");

    expect(formatPct(0)).toBe("0.00%");
    expect(formatPct(-12.345, 1)).toBe("-12.3%");
    expect(formatPct(5.5, 1)).toBe("+5.5%");
    expect(formatPct(Number.NaN)).toBe("n/a");

    expect(formatSpeedup(-50)).toEqual({ ratio: "2.00x", phrase: "2.00x faster" });
    expect(formatSpeedup(25)).toEqual({ ratio: "1.25x", phrase: "1.25x slower" });
    expect(formatSpeedup(0.1)).toEqual({ ratio: "1.00x", phrase: "essentially unchanged" });
    expect(formatSpeedup(-100)).toEqual({ ratio: "", phrase: "-100.00%" });

    expect(formatEquivalence("verified_by_stdout_sha256")).toEqual({
      label: "Output verified (SHA-256)",
      tone: "ok",
    });
    expect(formatEquivalence("verified_by_validator").tone).toBe("ok");
    expect(formatEquivalence("verified_by_stdout_sha256_and_validator").tone).toBe("ok");
    expect(formatEquivalence("verification_failed").tone).toBe("err");
    expect(formatEquivalence("declared_work_count").tone).toBe("muted");
    expect(formatEquivalence("unverified").tone).toBe("muted");

    expect(isDisassemblableSymbol("work")).toBe(true);
    expect(isDisassemblableSymbol("  ")).toBe(false);
    expect(isDisassemblableSymbol("[kernel, not sampled]")).toBe(false);
    expect(isDisassemblableSymbol("<inlined>")).toBe(false);
    expect(isDisassemblableSymbol("0x4012a0")).toBe(false);
    expect(displayIdentity({ command: "./a", display_name: "scalar" })).toBe("scalar");
    expect(displayIdentity({ command: "./a" })).toBe("./a");
  });

  test("buildTimeAxis produces distinct monotonic labels across degenerate and wide ranges", () => {
    const cases: [number, number][] = [
      [0, 0],
      [10_000_000, 10_000_000],
      [999_999, 1_000_001],
      [22_000_000, 46_000_000],
      [950_000_000, 1_020_000_000],
      [Number.NaN, Number.POSITIVE_INFINITY],
    ];
    for (const [lo, hi] of cases) {
      const axis = buildTimeAxis(lo, hi);
      expect(axis.ticksNs.length).toBeGreaterThanOrEqual(2);
      expect(axis.hiNs).toBeGreaterThan(axis.loNs);
      if (Number.isFinite(lo) && Number.isFinite(hi) && hi > 0) {
        expect(axis.loNs).toBeLessThanOrEqual(lo);
        expect(axis.hiNs).toBeGreaterThanOrEqual(hi);
      }
      const labels = axis.ticksNs.map(axis.formatTick);
      expect(new Set(labels).size).toBe(labels.length);
    }
  });
});
