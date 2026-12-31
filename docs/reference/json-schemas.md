# Machine-readable JSON output (`schema_version: 1`)

Version and build-ID keys distinguish self-describing CLI help from artifact readers and recorders:

- **`microscope help --json --depth 1`** emits `schema_version: 1`, `version`, and `build_id` (CLI metadata only; there is no separate recorded artifact).
- **`microscope profile --json`**, **`microscope profile --base ... --json`**, and **`microscope bench --json`** emit `schema_version: 1`, `reader_version`, and `reader_build_id`.
- Profile and diff reports additionally distinguish the recorder from the reader via `metadata.recorder_version` / `metadata.recorder_build_id` (and `base_metadata.recorder_version` / `base_metadata.recorder_build_id` in diff mode).

## 0. Compact CLI help (`microscope help --json --depth 1`)

```json
{
  "schema_version": 1,
  "version": "0.1.0",
  "build_id": "5dfe837ed",
  "name": "microscope",
  "subcommands": []
}
```

## 1. Single profile report (`microscope profile out.usprof --json`)

```json
{
  "schema_version": 1,
  "reader_version": "0.1.0",
  "reader_build_id": "5dfe837ed",
  "metadata": {
    "program": "workload",
    "source": "samples",
    "recorder_version": "0.1.0",
    "recorder_build_id": "5dfe837ed",
    "samples": 633,
    "weight": 2000000000,
    "weight_unit": "nanoseconds",
    "metric_unit": "nanoseconds",
    "cpu_seconds": 2.0,
    "lost_samples": 0,
    "symbolized": true,
    "truncated": false
  },
  "coverage": {
    "observed_samples": 633,
    "sampled_weight": 1380000000,
    "counted_weight": 2000000000,
    "total_weight": 2000000000,
    "unit": "nanoseconds",
    "coverage_pct": 69.0,
    "coverage_method": "sampled_cpu_ns / counted_cpu_ns",
    "unsampled_handling": "kernel_row",
    "has_unsampled_kernel_row": true,
    "unsampled_kernel_weight": 620000000,
    "lost_samples": 0,
    "lost_records": 0,
    "truncated_stacks": 0,
    "unsymbolized_frames": 0,
    "recorder_cpu_ns": 12000000,
    "recorder_loading_ns": 4000000,
    "recorder_setup_ns": 3000000,
    "estimated_per_function_metric": false
  },
  "runs": {
    "runs": 3,
    "unit": "nanoseconds",
    "per_run_available": true,
    "values": [1000000000, 1000000000, 10000000000],
    "total": 12000000000,
    "mean": 4000000000.0,
    "stddev": 5196152422.706632,
    "min": 1000000000,
    "max": 10000000000,
    "median": 1000000000.0
  },
  "hardware_counters": {
    "cycles": 4000000000,
    "instructions": 8000000000,
    "ipc": 2.0
  },
  "functions": [
    {
      "name": "candidate_memcpy",
      "qualified_name": "candidate_memcpy (= candidate_memmove)",
      "aliases": ["candidate_memmove"],
      "shared_code": {
        "module": "/app/workload",
        "module_build_id": "deadbeef",
        "start": 6096,
        "end": 6224,
        "aliases": ["candidate_memmove"],
        "note": "samples cannot distinguish callers' intended names; cost is counted once, never split"
      },
      "own_weight": 1380000000,
      "total_weight": 1380000000,
      "own_pct": 69.0,
      "total_pct": 69.0
    }
  ],
  "diagnostics": [
    {
      "code": "kernel_stacks_unsampled",
      "severity": "warning",
      "message": "Sampled 69% of CPU time (31% unsampled kernel time is shown separately as [kernel, not sampled]); function totals reflect user-space samples only. Grant CAP_BPF/CAP_PERFMON or record with --kernel-stacks to attribute kernel time to callers."
    }
  ]
}
```

For older captures that lack recorder build metadata or per-repetition records:
- `metadata.recorder_version` and `metadata.recorder_build_id` are explicitly `"unknown"` (never substituted with `reader_version` / `reader_build_id`).
- `coverage.unsampled_handling` is `"scaled"` or `"unknown"` when `[kernel, not sampled]` is absent.
- `repetitions.recoverable` is `false` with an explicit `unavailable_reason`.

## 2. Profile comparison (`microscope profile --base before.usprof after.usprof --json`)

```json
{
  "schema_version": 1,
  "reader_version": "0.1.0",
  "reader_build_id": "5dfe837ed",
  "diff": {
    "unit": "nanoseconds",
    "total_before": 6715000000,
    "total_after": 9626000000,
    "total_delta": 2911000000,
    "total_pct_change": 43.35,
    "comparison": {
      "normalization": "per_run",
      "unit": "nanoseconds",
      "base_runs": 2,
      "current_runs": 3,
      "aggregate_before": 6715000000,
      "aggregate_after": 9626000000,
      "normalized_before": 3357500000,
      "normalized_after": 3208666667,
      "normalized_pct_change": -4.43,
      "noise_evaluation": {
        "basis": "per_run_mean",
        "evaluated_metric": "nanoseconds",
        "within_variance": true
      }
    }
  },
  "diagnostics": [
    {
      "code": "within_run_variance",
      "severity": "warning",
      "message": "Note: the per-run mean change (-4.4%) is within run-to-run variance; record more runs (--repeat N) to confirm."
    }
  ]
}
```

Stable diagnostic codes include: `single_run_comparison`, `one_sided_repetitions`, `within_run_variance`, `metric_spread_unavailable`, `effective_clock_divergence`, `arguments_mismatch`, `cpu_model_mismatch`, `cpu_affinity_mismatch`, `sampling_source_mismatch`, `kernel_stacks_mismatch`, `coverage_mismatch`, `hw_counters_mismatch`, `low_sample_count`, `kernel_stacks_unsampled`, `low_coverage`, and `shared_code_alias`.

## 3. Paired benchmark (`microscope bench ./before ./after --json`)

```json
{
  "schema_version": 1,
  "reader_version": "0.1.0",
  "reader_build_id": "5dfe837ed",
  "baseline": {
    "command": "./before",
    "resolved_path": "/work/before",
    "sha256": "..."
  },
  "environment": {
    "cwd": "/work",
    "requested_cpu": "2",
    "effective_cpu": "2",
    "process_startup_included": true,
    "workload_equivalence": "verified_by_stdout_sha256",
    "work_count_per_pair_side": 1,
    "warmup_per_build": 3,
    "calibration": {
      "target_ns": 90000000,
      "chosen_work_count": 3,
      "max_work_count": 1024,
      "capped": false,
      "shortfall": false,
      "builds": [
        { "build": "baseline", "command": "./before", "achieved_wall_ns": 300000000, "met_target": true, "shortfall_ns": 0 },
        { "build": "candidate-1", "command": "./after", "achieved_wall_ns": 120000000, "met_target": true, "shortfall_ns": 0 }
      ]
    }
  },
  "phase_failures": [],
  "candidates": [
    {
      "candidate_index": 1,
      "candidate": { "command": "./after", "resolved_path": "/work/after", "sha256": "..." },
      "stats": {
        "primary_metric": "wall time per completed process",
        "primary_unit": "nanoseconds",
        "estimator": "median of paired percentage changes: 100 * (candidate / baseline - 1)",
        "interval_method": "exact binomial sign-test 95% order-statistic interval",
        "threshold_pct": 2.0,
        "total_pairs": 30,
        "usable_pairs": 30,
        "invalid_pairs": 0,
        "ab_pairs": 15,
        "ba_pairs": 15,
        "paired_wall_pct_median": -20.0,
        "paired_wall_pct_ci": {
          "low_pct": -22.4,
          "high_pct": -17.6,
          "nominal_level": 0.95,
          "achieved_coverage": 0.957,
          "method": "exact_binomial_sign_test_95"
        },
        "verdict": "faster",
        "outlier_removal": "none (all raw pairs retained)"
      },
      "pairs": [
        {
          "pair_index": 1,
          "order": "AB",
          "work_count": 1,
          "usable": true,
          "paired_wall_pct_change": -20.0
        }
      ]
    }
  ],
  "overall_verdict": "faster"
}
```

When verification fails (in calibration, warmup, measured pairs, or follow-up profiling), `workload_equivalence` is `"verification_failed"` (never `"verified_by_..."`), `overall_verdict` is `"invalid"` (exit code `4`), and `winner` is omitted. When `--profile` fails after valid timing pairs, `pairs` and `stats` timings are retained intact while `profile_explanation` reports `"available": false`, `"status": "unavailable"`, `"phase": "profile"`, and `"failure"` with the build, exit code/signal/timeout, and detail.

When `-L` / `--param` parameter sweeps are used (for example `microscope bench ./before ./after -L size=64,1024 --json -- --size {size}`), the JSON root has `"kind": "bench_sweep"`, `"parameters": [{ "name": "size", "values": ["64", "1024"] }]`, `"cases": [{ "case_index": 1, "parameters": { "size": "64" }, "label": "size=64", "report": { ... } }]`, and `"overall_verdict"`. Both single reports and sweeps can be re-rendered or re-evaluated offline with `microscope bench show bench.json --threshold 5.0` or explored in the browser with `microscope web bench.json` or `--web`.
