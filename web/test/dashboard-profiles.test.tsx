import { expect, test, vi } from "vitest";

import { pick } from "../src/dashboards/focus";
import { createProfiles } from "../src/dashboards/profiles";
import { fleetBody } from "../src/fleet/body";
import { FleetClient } from "../src/fleet/client";
import { openCloud } from "../src/profiler/cloud";
import { EMPTY_TREE } from "../src/profiler/model";
import shop from "./fixtures/captures/shop-head.usprof?url";

test("a span uses the capture clock and only the profiled process's root service", async () => {
  const profiles = createProfiles();
  const signal = new AbortController().signal;
  const bytes = vi.fn(async () => (await fetch(shop)).arrayBuffer());
  const scope = { org: 0, runStartNs: "1763999999900000000" };
  const span = pick(
    {},
    {
      kind: "rows",
      truncated: false,
      columns: [
        { name: "ts", type: "timestamp" },
        { name: "duration", type: "duration" },
        { name: "service", type: "string" },
      ],
      rows: [["1764000000100000001", 200000000, "checkout"]],
    },
    0,
    "",
  ).span;
  const roots = [["checkout", "staging"]];
  try {
    await profiles.open([{ name: "shop", bytes }]);
    const request = vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      Promise.resolve(
        Response.json({
          columns: [
            { name: "service", type: "string" },
            { name: "env", type: "string" },
          ],
          rows: roots,
        }),
      ),
    );
    const tree = await profiles.read({ ...scope, ...span }, signal);
    const first = tree.frames[0];
    if (!first) throw new Error("No shop samples in the selected span");
    expect(profiles.analysis(first)?.source).toMatchObject({
      kind: "capture",
      range: { start: 100000001, end: 300000001 },
    });
    expect(request.mock.calls[0]?.[1]?.body).toContain(
      "pid = 4242 AND parent_id = '0000000000000000'",
    );
    const other = await profiles.read({ ...scope, ...span, service: "inventory" }, signal);
    expect(other.frames).toEqual([]);
    roots.push(["inventory", "staging"]);
    expect((await profiles.read({ ...scope, ...span }, signal)).frames).toEqual([]);
    const before = await profiles.read({ ...scope, toNs: "1764000000000000000" }, signal);
    expect(before.frames).toEqual([]);
    expect(bytes).toHaveBeenCalledOnce();
  } finally {
    vi.restoreAllMocks();
    profiles.dispose();
  }
});

test("fleet comparison preserves the host, function and adjacent epoch nanoseconds", async () => {
  const profiles = createProfiles();
  const query = vi.spyOn(FleetClient.prototype, "query").mockResolvedValue({
    tree: { ...EMPTY_TREE, baseTotal: new Float64Array(), baseWeight: 0 },
    samples: 0,
    gaps: [],
    locked: false,
    coarse: false,
    truncated: false,
    unit: "nanoseconds",
    newestDataNs: null,
  });
  try {
    await profiles.read(
      {
        org: 1,
        project: 2,
        host: "node-a",
        fn: "charge",
        compare: { kind: "shift", offset_secs: 3600 },
        fromNs: "1797074010451687435",
        toNs: "1797074010451687436",
      },
      new AbortController().signal,
    );
    const body = structuredClone(query.mock.calls[0]?.[1]);
    expect(body).toMatchObject({
      scope: {
        org_id: 1,
        project_ids: [2],
        filters: [{ dimension: "host.name", value: "node-a" }],
        selection: { kind: "function", name: "charge" },
        compare: { kind: "shift", offset_secs: 3600 },
      },
    });
    expect(fleetBody(body)).toContain(
      '"start_time":1797074010451687435,"end_time":1797074010451687436',
    );
  } finally {
    query.mockRestore();
    profiles.dispose();
  }
});

test("a server capture stays on its capture endpoint instead of querying the fleet", async () => {
  const profiles = createProfiles();
  const request = vi
    .spyOn(globalThis, "fetch")
    .mockResolvedValueOnce(Response.json({ name: "large", duration: 100, unit: "samples" }))
    .mockResolvedValueOnce(
      Response.json({ nodes: 0, keys: [], samples: 0, weight: 0, base: null }),
    );
  try {
    const opened = await openCloud("42", true);
    if (opened.where !== "server") throw new Error("Expected a server capture");
    profiles.openServer(opened.capture);
    const result = await profiles.read({ org: 0 }, new AbortController().signal);
    expect(result).toMatchObject({ frames: [], unit: "samples" });
    expect(request.mock.calls[1]?.[0]).toBe("/api/captures/42/query");
    expect(request.mock.calls[1]?.[1]?.body).toContain('"method":"profileTree"');
  } finally {
    request.mockRestore();
    profiles.dispose();
  }
});
