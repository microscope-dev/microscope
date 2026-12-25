import type { Dashboard } from "./model";

export interface BucketSpec {
  /** SQL interval literal accepted by `time_bucket(ts, '...')`. */
  interval: string;
  /** Human-readable unit suffix for panel titles (e.g. `per second`, `per minute`). */
  perLabel: string;
}

const LADDER: readonly { ns: number; interval: string; perLabel: string }[] = [
  { ns: 100e6, interval: "100 milliseconds", perLabel: "per 100 ms" },
  { ns: 250e6, interval: "250 milliseconds", perLabel: "per 250 ms" },
  { ns: 500e6, interval: "500 milliseconds", perLabel: "per 500 ms" },
  { ns: 1e9, interval: "1 second", perLabel: "per second" },
  { ns: 2e9, interval: "2 seconds", perLabel: "per 2 seconds" },
  { ns: 5e9, interval: "5 seconds", perLabel: "per 5 seconds" },
  { ns: 10e9, interval: "10 seconds", perLabel: "per 10 seconds" },
  { ns: 15e9, interval: "15 seconds", perLabel: "per 15 seconds" },
  { ns: 30e9, interval: "30 seconds", perLabel: "per 30 seconds" },
  { ns: 60e9, interval: "1 minute", perLabel: "per minute" },
  { ns: 300e9, interval: "5 minutes", perLabel: "per 5 minutes" },
  { ns: 900e9, interval: "15 minutes", perLabel: "per 15 minutes" },
  { ns: 3600e9, interval: "1 hour", perLabel: "per hour" },
];

const DEFAULT_BUCKET: BucketSpec = { interval: "1 minute", perLabel: "per minute" };

/**
 * Picks a time-series bucket interval targeting ~15 bars across `durationNs`, so short local runs
 * (e.g. 10 seconds) show granular bars instead of one solid 1-minute block.
 */
export function pickBucket(durationNs: bigint | number | null | undefined): BucketSpec {
  if (durationNs === null || durationNs === undefined) {
    return DEFAULT_BUCKET;
  }
  const span = Number(durationNs);
  if (!Number.isFinite(span) || span <= 0) {
    return DEFAULT_BUCKET;
  }
  const target = span / 15;
  const match = LADDER.find((each) => each.ns >= target) ?? LADDER.at(-1);
  return match ? { interval: match.interval, perLabel: match.perLabel } : DEFAULT_BUCKET;
}

/** Computes a run's duration in nanoseconds from `/api/run` metadata, or null if unknown. */
export function runDurationNs(run: Record<string, unknown>, nowMs = Date.now()): bigint | null {
  if (typeof run.started_at_ns !== "string" || !/^\d+$/u.test(run.started_at_ns)) {
    return null;
  }
  const start = BigInt(run.started_at_ns);
  const end =
    typeof run.ended_at_ns === "string" && /^\d+$/u.test(run.ended_at_ns)
      ? BigInt(run.ended_at_ns)
      : BigInt(Math.round(nowMs)) * 1_000_000n;
  return end > start ? end - start : null;
}

const ONE_MINUTE_BUCKET = /time_bucket\s*\(\s*ts\s*,\s*'1 minute'\s*\)/giu;

/** Adapts default 1-minute time_bucket panels in a local dashboard to the run's duration. */
export function adaptDashboardBuckets(
  dashboard: Dashboard,
  durationNs: bigint | number | null | undefined,
): Dashboard {
  const bucket = pickBucket(durationNs);
  if (bucket.interval === DEFAULT_BUCKET.interval) {
    return dashboard;
  }
  return {
    ...dashboard,
    panels: dashboard.panels.map((panel) => {
      if (!panel.sql || !ONE_MINUTE_BUCKET.test(panel.sql)) {
        return panel;
      }
      ONE_MINUTE_BUCKET.lastIndex = 0;
      return {
        ...panel,
        title: panel.title.replace(/\bper minute$/iu, bucket.perLabel),
        sql: panel.sql.replace(ONE_MINUTE_BUCKET, `time_bucket(ts, '${bucket.interval}')`),
      };
    }),
  };
}
