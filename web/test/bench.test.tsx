import { afterEach, describe, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { BenchPage } from "../src/bench/BenchPage";
import type { BenchReport, PairObservation, PairedComparisonStats } from "../src/bench/model";
import { PairedChart } from "../src/bench/PairedChart";
import { expectAccessible, render } from "./render";

function makeStats(
  baseMs: number,
  candMs: number,
  pct: number,
  baseIpc: number,
  candIpc: number,
): PairedComparisonStats {
  return {
    primary_metric: "wall time per completed process",
    primary_unit: "nanoseconds",
    estimator: "median",
    interval_method: "exact_binomial_sign_test_95",
    threshold_pct: 2.0,
    total_pairs: 6,
    usable_pairs: 6,
    invalid_pairs: 0,
    ab_pairs: 3,
    ba_pairs: 3,
    baseline_wall: {
      unit: "nanoseconds",
      count: 6,
      median: baseMs * 1e6,
      iqr: 1e6,
      mad: 5e5,
      q25: (baseMs - 0.5) * 1e6,
      q75: (baseMs + 0.5) * 1e6,
      min: (baseMs - 1) * 1e6,
      max: (baseMs + 1) * 1e6,
    },
    candidate_wall: {
      unit: "nanoseconds",
      count: 6,
      median: candMs * 1e6,
      iqr: 1e6,
      mad: 5e5,
      q25: (candMs - 0.5) * 1e6,
      q75: (candMs + 0.5) * 1e6,
      min: (candMs - 1) * 1e6,
      max: (candMs + 1) * 1e6,
    },
    baseline_ipc_median: baseIpc,
    candidate_ipc_median: candIpc,
    paired_wall_pct_median: pct,
    paired_wall_pct_iqr: 0,
    paired_wall_pct_ci: {
      low_pct: pct,
      high_pct: pct,
      nominal_level: 0.95,
      achieved_coverage: 0.9688,
      method: "exact_binomial_sign_test_95",
    },
    verdict: pct < -2 ? "faster" : "practically_equivalent",
    verdict_reason: "synthetic",
    outlier_removal: "none",
  };
}

function makePairs(baseMs: number, candMs: number, workCount = 1): PairObservation[] {
  const pct = ((candMs - baseMs) * 100) / baseMs;
  return Array.from({ length: 6 }, (_, i) => ({
    pair_index: i + 1,
    order: i % 2 === 0 ? "AB" : "BA",
    work_count: workCount,
    baseline: {
      wall_ns: baseMs * 1e6 * workCount,
      cycles: 100_000_000 * workCount,
      exit_code: 0,
      timed_out: false,
      check_ok: true,
    },
    candidate: {
      wall_ns: candMs * 1e6 * workCount,
      cycles: 60_000_000 * workCount,
      exit_code: 0,
      timed_out: false,
      check_ok: true,
    },
    usable: true,
    paired_wall_pct_change: pct,
  }));
}

function sampleReport(): BenchReport {
  return {
    schema_version: 1,
    reader_version: "0.1.0",
    reader_build_id: "test",
    baseline: { command: "./o0", display_name: "O0" },
    environment: {
      cwd: "/tmp",
      cpu_model: "Test CPU",
      os: "linux",
      workload_equivalence: "verified_by_stdout_sha256",
      shared_args: [],
      work_count_per_pair_side: 1,
      warmup_per_build: 1,
    },
    candidates: [
      {
        candidate_index: 1,
        candidate: { command: "./same", display_name: "Same" },
        stats: makeStats(20, 20, 0.0, 2.0, 2.0),
        pairs: makePairs(20, 20),
        profile_explanation: {
          available: true,
          status: "available",
          phase: "profile",
          baseline_profile: "/tmp/base.usprof",
          candidate_profile: "/tmp/cand1.usprof",
          unit: "nanoseconds",
          work_denominator: 1,
          total_before_ns: 20e6,
          total_after_ns: 20e6,
          total_delta_ns: 0,
          raw_total_before_ns: 20e6,
          raw_total_after_ns: 20e6,
          raw_total_delta_ns: 0,
          unmatched_symbols: 0,
          note: "synthetic",
          top_changes: [
            {
              function: "work",
              status: "changed",
              before_own_ns: 10e6,
              after_own_ns: 10e6,
              delta_own_ns: 0,
              share_before_pct: 50,
              share_after_pct: 50,
              sampled_estimate: true,
            },
          ],
        },
      },
      {
        candidate_index: 2,
        candidate: { command: "./o2", display_name: "O2" },
        stats: makeStats(20, 10, -50.0, 2.0, 3.0),
        pairs: makePairs(20, 10),
      },
    ],
    overall_verdict: "faster",
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("PairedChart", () => {
  test("normalizes work_count > 1, supports click-to-pin and invalid pairs, and is accessible", async () => {
    const pairs = makePairs(20, 10, 5);
    const sixth = pairs.at(5);
    if (sixth) {
      const { paired_wall_pct_change: _, ...rest } = sixth;
      pairs[5] = {
        ...rest,
        usable: false,
        exclusion_reason: "exit 1",
      };
    }

    const root = render(() => (
      <PairedChart
        stats={makeStats(20, 10, -50, 2.0, 3.0)}
        pairs={pairs}
        baselineLabel="O0"
        candidateLabel="O2"
      />
    ));

    // Clicking a run pins the per-unit readout (20.00 ms -> 10.00 ms, 60.0M cyc, NOT 100.00 ms / 300.0M).
    const firstDot = root.querySelector('circle[data-series="baseline"]') as HTMLElement;
    await userEvent.click(firstDot);
    await userEvent.unhover(firstDot);
    const readout = page.getByTestId("bench-pair-readout");
    await expect.element(readout).toHaveTextContent("#1 20.00 ms → 10.00 ms (-50.00%), 60.0M cyc");

    // Focusing an invalid run marker displays its exclusion reason via keyboard navigation.
    const invalidMark = root.querySelector("text[role='button']") as SVGElement;
    invalidMark.focus();
    await expect.element(readout).toHaveTextContent("#6 invalid (exit 1)");

    await expectAccessible(root);
  });
});

describe("BenchPage", () => {
  test("renders 0.0% delta, updates IPC across candidates, loads disassembly, and passes axe", async () => {
    const report = sampleReport();
    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/api/bench/disassemble")) {
        return Promise.resolve(
          new Response(
            JSON.stringify({
              symbol: "work",
              base_symbol: "work",
              before: {
                module: "/tmp/o0",
                weight: 10e6,
                instructions: [
                  { address: "0x1000", text: "add rax, 1", own: 8e6, total: 8e6, share_pct: 80.0 },
                ],
              },
              after: null,
              before_error: null,
              after_error: "symbol inlined",
            }),
            { status: 200, headers: { "Content-Type": "application/json" } },
          ),
        );
      }
      return Promise.resolve(
        new Response(JSON.stringify(report), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
    });

    const root = render(() => <BenchPage />);

    // Candidate 1 has exact 0.0% Wall time & IPC delta (must render "0.0%", never "n/a").
    await expect
      .element(page.getByTestId("bench-verdict"))
      .toHaveTextContent("Practically equivalent");
    await expect.element(page.getByRole("cell", { name: "0.0%" }).first()).toBeVisible();

    // Open Disassembly diff tab and verify instruction row + partial error display.
    await userEvent.click(page.getByRole("tab", { name: "Disassembly diff" }));
    await expect.element(page.getByText("add rax, 1")).toBeVisible();
    await expect.element(page.getByText("symbol inlined")).toBeVisible();

    // Switch to Candidate 2 (no profile) -> resets to Overview and updates IPC delta from 0.0% to +50.0%.
    await userEvent.click(page.getByRole("button", { name: "O2" }));
    await expect.element(page.getByTestId("bench-verdict")).toHaveTextContent("Faster");
    await expect.element(page.getByRole("cell", { name: "+50.0%" })).toBeVisible();

    await expectAccessible(root);
  });

  test("shows EmptyState on 404 and ErrorState with retry on 500", async () => {
    let calls = 0;
    vi.spyOn(globalThis, "fetch").mockImplementation(() => {
      calls += 1;
      if (calls === 1) {
        return Promise.resolve(new Response("boom", { status: 500 }));
      }
      return Promise.resolve(new Response("not found", { status: 404 }));
    });

    render(() => <BenchPage />);
    await expect.element(page.getByRole("alert")).toBeVisible();
    await userEvent.click(page.getByRole("button", { name: "Try again" }));
    await expect.element(page.getByText("No benchmark report loaded")).toBeVisible();
  });
});
