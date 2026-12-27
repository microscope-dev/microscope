import { describe, expect, test } from "vitest";

import { adaptDashboardBuckets, pickBucket, runDurationNs } from "../src/dashboards/bucket";
import { pick } from "../src/dashboards/focus";
import type { Dashboard } from "../src/dashboards/model";
import health from "../src/dashboards/service-health.json";

describe("dynamic local dashboard bucket width", () => {
  test("chooses bucket intervals proportional to run duration", () => {
    expect(pickBucket(500e6)).toEqual({ interval: "100 milliseconds", perLabel: "per 100 ms" });
    expect(pickBucket(10e9)).toEqual({ interval: "1 second", perLabel: "per second" });
    expect(pickBucket(30e9)).toEqual({ interval: "2 seconds", perLabel: "per 2 seconds" });
    expect(pickBucket(120e9)).toEqual({ interval: "10 seconds", perLabel: "per 10 seconds" });
    expect(pickBucket(900e9)).toEqual({ interval: "1 minute", perLabel: "per minute" });
    expect(pickBucket(3600e9)).toEqual({ interval: "5 minutes", perLabel: "per 5 minutes" });
    expect(pickBucket(null)).toEqual({ interval: "1 minute", perLabel: "per minute" });
  });

  test("computes run duration from started_at_ns and ended_at_ns", () => {
    expect(
      runDurationNs({
        started_at_ns: "1700000000000000000",
        ended_at_ns: "1700000010000000000",
      }),
    ).toBe(10_000_000_000n);
    expect(runDurationNs({ started_at_ns: "1700000000000000000" }, 1_700_000_005_000)).toBe(
      5_000_000_000n,
    );
    expect(runDurationNs({})).toBeNull();
  });

  test("adapts service-health panels for a 10-second run without mutating the template", () => {
    const adapted = adaptDashboardBuckets(health as Dashboard, 10_000_000_000n);
    const requests = adapted.panels.find((panel) => panel.id === "requests");
    const errors = adapted.panels.find((panel) => panel.id === "errors");
    const duration = adapted.panels.find((panel) => panel.id === "duration");
    expect(requests?.title).toBe("Requests per second");
    expect(requests?.sql).toContain("time_bucket(ts, '1 second')");
    expect(errors?.title).toBe("Errors per second");
    expect(errors?.sql).toContain("time_bucket(ts, '1 second')");
    expect(errors?.sql).toContain("kind = 'server'");
    expect(duration?.sql).toContain("time_bucket(ts, '1 second')");
    expect(duration?.sql).toContain("kind = 'server'");
    // Non-bucket panels stay untouched.
    expect(adapted.panels.find((panel) => panel.id === "logs")?.sql).toBe(
      (health as Dashboard).panels.find((panel) => panel.id === "logs")?.sql,
    );
  });

  test("focus pick understands millisecond time_bucket intervals", () => {
    const focused = pick(
      {},
      {
        kind: "rows",
        truncated: false,
        columns: [
          { name: "t", type: "timestamp" },
          { name: "value", type: "int" },
        ],
        rows: [["1700000000000000000", 4]],
      },
      0,
      "SELECT time_bucket(ts, '250 milliseconds') AS t, count(*) AS value FROM spans GROUP BY t",
    );
    expect(focused.bucket).toEqual({
      fromNs: "1700000000000000000",
      toNs: "1700000000250000000",
    });
  });
});
