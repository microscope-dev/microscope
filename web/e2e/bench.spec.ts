import { execFile, spawn } from "node:child_process";
import { chmod, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { createInterface } from "node:readline";
import { promisify } from "node:util";

import { capture, expect, localApp, microscopeBinary, test } from "./support";

const execFileAsync = promisify(execFile);

const shopBase = capture("shop-base.usprof");
const shopHead = capture("shop-head.usprof");

async function makeScript(dir: string, name: string, body: string): Promise<string> {
  const file = path.join(dir, name);
  await writeFile(file, `#!/bin/sh\n${body}\n`);
  await chmod(file, 0o755);
  return file;
}

async function startBenchWeb(
  args: readonly string[],
  env: NodeJS.ProcessEnv,
): Promise<{ control: string; origin: string; stop: () => Promise<void> }> {
  const child = spawn(microscopeBinary, ["bench", ...args, "--web", "--no-open", "--port", "0"], {
    stdio: ["ignore", "pipe", "pipe"],
    env,
  });
  const stderr: string[] = [];
  createInterface({ input: child.stderr }).on("line", (line) => stderr.push(line));
  const control = await new Promise<string>((resolve, reject) => {
    createInterface({ input: child.stdout }).on("line", (line) => {
      if (line.startsWith("Open ")) {
        resolve(line.slice("Open ".length).trim());
      }
    });
    child.on("exit", (code) =>
      reject(new Error(`microscope bench --web exited with ${code}: ${stderr.join("\n")}`)),
    );
    child.on("error", reject);
  });
  const stop = async () => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    await new Promise<void>((resolve) => {
      child.once("exit", () => resolve());
      child.kill("SIGTERM");
    });
  };
  return { control, origin: new URL(control).origin, stop };
}

test("microscope bench --web shows paired verdict, chart, and live threshold re-evaluation", async ({
  page,
}) => {
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-bench-e2e-"));
  const pageErrors: string[] = [];
  page.on("pageerror", (err) => pageErrors.push(err.message));

  try {
    // sleep-ok: workload (controlled 40ms baseline slowdown for deterministic Faster verdict)
    const slow = await makeScript(dir, "slow.sh", "sleep 0.04; printf 'ok\\n'");
    const fast = await makeScript(dir, "fast.sh", "printf 'ok\\n'");

    const app = await startBenchWeb(
      [
        slow,
        fast,
        "-n",
        "before",
        "-n",
        "after",
        "--no-config",
        "-w",
        "0",
        "-r",
        "6",
        "--check-output",
      ],
      { ...process.env, XDG_STATE_HOME: path.join(dir, "state") },
    );
    try {
      await page.goto(app.control);
      await expect(page).toHaveURL(`${app.origin}/app/bench`);
      await expect(page.getByRole("heading", { name: "Benchmark" })).toBeVisible();
      await expect(page.getByRole("button", { name: "Expand sidebar" })).toBeVisible();

      const verdict = page.getByTestId("bench-verdict");
      await expect(verdict).toHaveText("Faster");
      await expect(page.getByTestId("bench-median-delta")).toContainText("-");

      // Wall-time distribution plots all 6 baseline and 6 candidate runs alongside the run-order chart.
      await expect(page.locator('circle[data-series="baseline"]')).toHaveCount(6);
      await expect(page.locator('circle[data-series="candidate"]')).toHaveCount(6);
      await expect(page.getByRole("region", { name: "Wall time by run" })).toBeVisible();

      // Focusing a run dot updates the synchronized pair readout.
      await page.locator('circle[data-series="baseline"]').first().focus();
      await expect(page.getByTestId("bench-pair-readout")).toContainText("#1");

      // Human-friendly verification badge and metrics table.
      await expect(page.getByText("Output verified (SHA-256)")).toBeVisible();
      await expect(page.getByRole("cell", { name: "Wall time" })).toBeVisible();

      // Threshold presets update the live threshold input cleanly.
      await page.getByRole("button", { name: "±5%" }).click();
      const threshold = page.getByLabel("Practical equivalence threshold percent");
      await expect(threshold).toHaveValue("5");

      // Raising the threshold above the measured speedup re-evaluates live to Practically equivalent.
      await threshold.fill("99");
      await expect(verdict).toHaveText("Practically equivalent");

      await threshold.fill("2");
      await expect(verdict).toHaveText("Faster");
      expect(pageErrors).toEqual([]);
    } finally {
      await app.stop();
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("bench web links paired timings to inline flamegraph diff and disassembly diff", async ({
  page,
}) => {
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-bench-prof-e2e-"));
  const pageErrors: string[] = [];
  page.on("pageerror", (err) => pageErrors.push(err.message));

  try {
    const reportPath = path.join(dir, "bench.json");
    const pairs = Array.from({ length: 8 }, (_, idx) => ({
      pair_index: idx + 1,
      order: idx % 2 === 0 ? "AB" : "BA",
      work_count: 1,
      baseline: { wall_ns: 20_000_000, exit_code: 0, timed_out: false, check_ok: true },
      candidate: { wall_ns: 14_000_000, exit_code: 0, timed_out: false, check_ok: true },
      usable: true,
      paired_wall_pct_change: -30.0,
    }));
    const report = {
      schema_version: 1,
      reader_version: "0.1.0",
      reader_build_id: "e2e",
      baseline: { command: "./before", display_name: "before" },
      environment: {
        cwd: dir,
        cpu_model: "e2e-cpu",
        os: "linux",
        process_startup_included: true,
        startup_note: "test",
        workload_equivalence: "verified_by_stdout_sha256",
        shared_args: [],
        shared_args_sha256: "deadbeef",
        work_count_per_pair_side: 1,
        warmup_per_build: 1,
      },
      candidates: [
        {
          candidate_index: 1,
          candidate: { command: "./after", display_name: "after" },
          stats: {
            primary_metric: "wall time per completed process",
            primary_unit: "nanoseconds",
            estimator: "median",
            interval_method: "exact_binomial_sign_test_95",
            threshold_pct: 2.0,
            total_pairs: 8,
            usable_pairs: 8,
            invalid_pairs: 0,
            ab_pairs: 4,
            ba_pairs: 4,
            baseline_wall: {
              unit: "nanoseconds",
              count: 8,
              median: 20_000_000,
              iqr: 100_000,
              mad: 50_000,
              q25: 19_950_000,
              q75: 20_050_000,
              min: 19_900_000,
              max: 20_100_000,
            },
            candidate_wall: {
              unit: "nanoseconds",
              count: 8,
              median: 14_000_000,
              iqr: 100_000,
              mad: 50_000,
              q25: 13_950_000,
              q75: 14_050_000,
              min: 13_900_000,
              max: 14_100_000,
            },
            paired_wall_pct_median: -30.0,
            paired_wall_pct_iqr: 0.0,
            paired_wall_pct_ci: {
              low_pct: -30.0,
              high_pct: -30.0,
              nominal_level: 0.95,
              achieved_coverage: 0.992,
              method: "exact_binomial_sign_test_95",
            },
            verdict: "faster",
            verdict_reason: "95% interval [-30.00%, -30.00%] lies entirely below -2.0%",
            outlier_removal: "none",
          },
          pairs,
          profile_explanation: {
            available: true,
            status: "available",
            phase: "profile",
            baseline_profile: shopBase,
            candidate_profile: shopHead,
            unit: "nanoseconds",
            work_denominator: 1,
            total_before_ns: 20_000_000,
            total_after_ns: 14_000_000,
            total_delta_ns: -6_000_000,
            raw_total_before_ns: 20_000_000,
            raw_total_after_ns: 14_000_000,
            raw_total_delta_ns: -6_000_000,
            unmatched_symbols: 0,
            note: "Follow-up profiles recorded after timing.",
            top_changes: [
              {
                function: "parse_json",
                status: "changed",
                before_own_ns: 10_000_000,
                after_own_ns: 4_000_000,
                delta_own_ns: -6_000_000,
                raw_before_own_ns: 10_000_000,
                raw_after_own_ns: 4_000_000,
                raw_delta_own_ns: -6_000_000,
                share_before_pct: 50.0,
                share_after_pct: 28.6,
                sampled_estimate: true,
              },
              {
                function: "[kernel, not sampled]",
                status: "changed",
                before_own_ns: 1_000_000,
                after_own_ns: 1_500_000,
                delta_own_ns: 500_000,
                raw_before_own_ns: 1_000_000,
                raw_after_own_ns: 1_500_000,
                raw_delta_own_ns: 500_000,
                share_before_pct: 5.0,
                share_after_pct: 10.7,
                sampled_estimate: true,
              },
            ],
          },
        },
      ],
      overall_verdict: "faster",
    };
    await writeFile(reportPath, JSON.stringify(report, null, 2));

    const app = await localApp([reportPath]);
    try {
      await page.goto(app.control);
      await expect(page).toHaveURL(`${app.origin}/app/bench`);
      await expect(page.getByTestId("bench-verdict")).toHaveText("Faster");
      await expect(page.getByRole("cell", { name: "parse_json" })).toBeVisible();

      // Open the inline Flamegraph diff tab and verify the WASM comparison board loads.
      await page.getByRole("tab", { name: "Flamegraph diff" }).click();
      await expect(
        page.getByRole("region", { name: "Change by stack", exact: true }).getByRole("listbox"),
      ).toBeVisible();

      // Switch back to Overview; synthetic [kernel, not sampled] frame omits Disassembly button.
      await page.getByRole("tab", { name: "Overview" }).click();
      await expect(page.getByRole("cell", { name: "[kernel, not sampled]" })).toBeVisible();
      const disasmButtons = page.getByRole("button", { name: "Disassembly" });
      await expect(disasmButtons).toHaveCount(1);
      await disasmButtons.click();

      const disasm = page.getByRole("region", { name: "Disassembly diff" });
      await expect(disasm).toBeVisible();
      await expect(page.getByRole("complementary", { name: "Changed functions" })).toBeVisible();
      await expect(
        disasm.getByRole("heading", { name: /Disassembly diff: parse_json/u }),
      ).toBeVisible();
      await expect(disasm.getByText("Baseline", { exact: true })).toBeVisible();
      await expect(disasm.getByText("Candidate", { exact: true })).toBeVisible();
      expect(pageErrors).toEqual([]);
    } finally {
      await app.stop();
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("bench web renders a -L parameter sweep matrix and switches active case on row click", async ({
  page,
}) => {
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-bench-sweep-e2e-"));
  const pageErrors: string[] = [];
  page.on("pageerror", (err) => pageErrors.push(err.message));

  try {
    const base = await makeScript(
      dir,
      "base.sh",
      // sleep-ok: workload (controlled 40ms slowdown for the 'heavy' sweep case only)
      'if [ "$1" = "heavy" ]; then sleep 0.04; fi; printf "%s\\n" "$1"',
    );
    const cand = await makeScript(
      dir,
      "cand.sh",
      // sleep-ok: workload (controlled 40ms regression for 'light' so the sweep has mixed Slower + Faster verdicts)
      'if [ "$1" = "light" ]; then sleep 0.04; fi; printf "%s\\n" "$1"',
    );
    const sweepJson = path.join(dir, "sweep.json");

    // Exit code reflects the aggregate sweep verdict: 0 (Faster / Practically equivalent),
    // 5 (Inconclusive), or 6 (Slower). Reject tool/CLI/invalid-measurement codes (1, 2, 4).
    try {
      await execFileAsync(
        microscopeBinary,
        [
          "bench",
          base,
          cand,
          "-n",
          "before",
          "-n",
          "after",
          "--no-config",
          "-L",
          "mode=light,heavy",
          "-w",
          "0",
          "-r",
          "6",
          "--check-output",
          "-o",
          sweepJson,
          "--",
          "{mode}",
        ],
        { env: { ...process.env, MICROSCOPE_BENCH_NO_STORE: "1" } },
      );
    } catch (err: unknown) {
      const code = (err as { code?: number }).code;
      if (code !== 5 && code !== 6) throw err;
    }

    const app = await localApp([sweepJson]);
    try {
      await page.goto(app.control);
      await expect(page).toHaveURL(`${app.origin}/app/bench`);
      const matrix = page.getByRole("region", { name: "Parameter sweep matrix" });
      await expect(matrix).toBeVisible();
      await expect(matrix.getByRole("cell", { name: "light" })).toBeVisible();
      await expect(matrix.getByRole("cell", { name: "heavy" })).toBeVisible();
      await expect(page.getByTestId("bench-verdict")).toHaveText("Slower");

      // Click the 'heavy' row and confirm the detail panel switches to its Faster verdict.
      await matrix.getByRole("row", { name: /heavy/u }).click();
      await expect(page.getByTestId("bench-verdict")).toHaveText("Faster");
      expect(pageErrors).toEqual([]);
    } finally {
      await app.stop();
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
