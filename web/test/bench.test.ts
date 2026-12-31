import { describe, expect, test } from "vitest";

import {
  displayIdentity,
  formatEquivalence,
  formatNs,
  formatSi,
  formatSpeedup,
  isDisassemblableSymbol,
  parseBenchArtifact,
  reevaluateVerdict,
  type PairedComparisonStats,
} from "../src/bench/model";

function statsWithCi(low: number, high: number, usable = 10, invalid = 0): PairedComparisonStats {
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
    paired_wall_pct_ci: {
      low_pct: low,
      high_pct: high,
      nominal_level: 0.95,
      achieved_coverage: 0.9785,
      method: "exact_binomial_sign_test_95",
    },
    verdict: "faster",
    verdict_reason: "synthetic",
    outlier_removal: "none",
  };
}

describe("bench model", () => {
  test("reevaluateVerdict matches threshold boundaries and invalidation", () => {
    const faster = statsWithCi(-12.0, -8.0);
    expect(reevaluateVerdict(faster, 2.0, false).verdict).toBe("faster");
    expect(reevaluateVerdict(faster, 10.0, false).verdict).toBe("inconclusive");
    expect(reevaluateVerdict(faster, 15.0, false).verdict).toBe("practically_equivalent");
    expect(reevaluateVerdict(faster, 2.0, true).verdict).toBe("invalid");

    const slower = statsWithCi(6.0, 14.0);
    expect(reevaluateVerdict(slower, 2.0, false).verdict).toBe("slower");
    expect(reevaluateVerdict(slower, 10.0, false).verdict).toBe("inconclusive");
    expect(reevaluateVerdict(slower, 20.0, false).verdict).toBe("practically_equivalent");

    const broken = statsWithCi(-12.0, -8.0, 9, 1);
    expect(reevaluateVerdict(broken, 2.0, false).verdict).toBe("invalid");
  });

  test("parseBenchArtifact distinguishes single reports and parameter sweeps", () => {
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
  });

  test("formats nanosecond durations, SI counts, speedups, and display names", () => {
    expect(formatNs(0)).toBe("0 ns");
    expect(formatNs(540)).toBe("540.0 ns");
    expect(formatNs(42_500)).toBe("42.5 us");
    expect(formatNs(12_340_000)).toBe("12.34 ms");
    expect(formatNs(2_500_000_000)).toBe("2.500 s");
    expect(formatSi(850)).toBe("850");
    expect(formatSi(4_200)).toBe("4.20K");
    expect(formatSi(170_700_000)).toBe("170.7M");
    expect(formatSi(1_041_647_671)).toBe("1.04G");
    expect(formatSpeedup(-50)).toEqual({ ratio: "2.00x", phrase: "2.00x faster" });
    expect(formatSpeedup(25)).toEqual({ ratio: "1.25x", phrase: "1.25x slower" });
    expect(formatEquivalence("verified_by_stdout_sha256")).toEqual({
      label: "Output verified (SHA-256)",
      tone: "ok",
    });
    expect(isDisassemblableSymbol("work")).toBe(true);
    expect(isDisassemblableSymbol("[kernel, not sampled]")).toBe(false);
    expect(displayIdentity({ command: "./a", display_name: "scalar" })).toBe("scalar");
    expect(displayIdentity({ command: "./a" })).toBe("./a");
  });
});
