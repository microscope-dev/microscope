import { expect, test, vi } from "vitest";
import { page } from "vitest/browser";

import { TraceDetail } from "../src/dashboards/trace/TraceDetail";
import { waterfall } from "../src/dashboards/trace/waterfall";
import { FleetClient } from "../src/fleet/client";
import { EMPTY_TREE } from "../src/profiler/model";
import { render } from "./render";

const trace = "1234567890abcdef1234567890abcdef";
const root = "1111111111111111";
const child = "2222222222222222";
const zero = "0000000000000000";
const epoch = 1797880696109878782n;

test("cycles and missing parents keep every row and preserve nanosecond offsets", () => {
  const result = waterfall({
    kind: "rows",
    truncated: false,
    columns: [],
    rows: [
      [String(epoch), 3, "child", "db", "unset", child, root],
      [String(epoch + 1n), 4, "orphan", "api", "unset", root, "missing"],
      [String(epoch + 2n), 0, "cycle", "db", "error", "a", "b"],
      [String(epoch + 3n), 0, "cycle", "db", "unset", "b", "a"],
    ],
  });
  expect(result?.incomplete).toBe(true);
  expect(result?.duration).toBe(5n);
  expect(result?.spans.map((s) => [s.id, s.depth])).toEqual([
    [root, 0],
    [child, 1],
    ["a", 0],
    ["b", 1],
  ]);
});

test("jump to error reads only that span's logs across services in the original trace window", async ({
  onTestFinished,
}) => {
  const scope = {
    org: 1,
    project: 2,
    environment: "dev",
    service: "api",
    fromNs: String(epoch),
    toNs: String(epoch + 5000n),
  };
  const requests: string[] = [];
  const request = vi.spyOn(globalThis, "fetch").mockImplementation((_url, init) => {
    const body = String(init?.body);
    requests.push(body);
    const rows = body.includes("FROM logs")
      ? [[String(epoch + 25n), "error", "pool exhausted"]]
      : [
          [String(epoch), 500, "checkout", "api", "unset", root, zero, "server", "", "200"],
          [
            String(epoch + 20n),
            50,
            "select stock",
            "db",
            "error",
            child,
            root,
            "client",
            "timeout",
            null,
          ],
        ];
    const columns = rows[0]?.map((_, i) => ({ name: String(i), type: "string" }));
    const lines = [
      { type: "meta", schema_version: 1, columns },
      ...rows.map((values) => ({ type: "row", values })),
    ];
    return Promise.resolve(new Response(lines.map((line) => JSON.stringify(line)).join("\n")));
  });
  onTestFinished(() => {
    request.mockRestore();
  });
  render(() => <TraceDetail scope={scope} trace={trace} span={root} back={() => {}} />);
  await expect.element(page.getByText(root)).toBeVisible();
  await page.getByRole("button", { name: "Jump to first error" }).click();
  await expect.element(page.getByText("pool exhausted", { exact: false })).toBeVisible();
  expect(requests).toHaveLength(2);
  for (const body of requests) {
    expect(body).toContain(`"trace_id":"${trace}"`);
    expect(body).toContain(`"from_ns":${epoch}`);
    expect(body).not.toContain('"service":');
  }
  expect(requests[1]).toContain(`span_id = '${child}'`);

  const cpu = vi.spyOn(FleetClient.prototype, "query").mockResolvedValue({
    tree: EMPTY_TREE,
    samples: 0,
    gaps: [],
    locked: false,
    coarse: false,
    truncated: false,
    unit: "nanoseconds",
    newestDataNs: null,
  });
  onTestFinished(() => {
    cpu.mockRestore();
  });
  await page.getByRole("button", { name: "Nearby CPU" }).click();
  await expect.element(page.getByText("No CPU samples in this window.")).toBeVisible();
  expect(cpu.mock.calls[0]?.[1]).toMatchObject({
    scope: {
      org_id: 1,
      project_ids: [2],
      filters: [
        { dimension: "service.name", value: "db" },
        { dimension: "deployment.environment", value: "dev" },
      ],
      time_range: { start_time: epoch + 20n, end_time: epoch + 70n },
    },
  });
});
