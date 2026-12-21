import { expect, test } from "vitest";

import { ApiError } from "../src/api";
import {
  linkedFocus,
  linkedTrace,
  narrow,
  pick,
  profileScope,
  sqlFocus,
  waterfallTraces,
  withoutFocus,
} from "../src/dashboards/focus";
import type { Panel, Rows } from "../src/dashboards/model";
import { type Answer, refreshes } from "../src/dashboards/refresh";
import { decodeRows } from "../src/dashboards/sql";

const panel: Panel = {
  id: "logs",
  title: "Logs",
  sql: "select * from logs",
  width: 6,
  view: "logs",
};
const result: Rows = { kind: "rows", columns: [], rows: [], truncated: false };

test("live function links preserve the symbol and fleet filters when selecting and clearing", () => {
  const scope = { org: 7, service: "store", environment: "prod" };
  const search = "?org=7&service=store&environment=prod&fn=C%2B%2B%3A%3Aread";
  expect(profileScope(scope, linkedFocus("live", search))).toEqual({ ...scope, fn: "C++::read" });
  expect(withoutFocus(search)).toBe("?environment=prod&org=7&service=store");
  expect(linkedFocus("live", withoutFocus(search))).toEqual({});
  expect(linkedFocus("service-health", search)).toEqual({});
});

test("trace links select detail without narrowing overview reads", () => {
  const trace = "0123456789abcdef0123456789abcdef";
  const search = `?service=store&trace=${trace.toUpperCase()}`;
  expect(linkedTrace(search)).toBe(trace);
  expect(linkedFocus("service-health", search)).toEqual({});
  expect(withoutFocus(`${search}&span=0123456789abcdef`)).toBe("?service=store");
  expect(linkedFocus("live", search)).toEqual({});
  for (const bad of [trace.slice(1), "0".repeat(32), "z".repeat(32)]) {
    expect(linkedTrace(`?trace=${bad}`)).toBeUndefined();
  }
});

test("mixed waterfalls group interleaved spans by the mapped trace column without reordering", () => {
  const data: Rows = {
    ...result,
    columns: [
      { name: "id", type: "string" },
      { name: "trace_id", type: "string" },
    ],
    rows: [
      ["a", "1"],
      ["b", "1"],
      ["a", "2"],
    ],
  };
  const groups = waterfallTraces(data, { trace: "id" });
  expect(groups?.get("a")).toEqual([
    ["a", "1"],
    ["a", "2"],
  ]);
  expect(waterfallTraces(data)?.get("1")).toEqual(data.rows.slice(0, 2));
  expect(waterfallTraces({ ...data, rows: data.rows.slice(0, 2) })).toBeUndefined();
});

test("CPU overlap stays inside the board, bucket and service even for partial spans", () => {
  const scope = { org: 1, service: "checkout", fromNs: "130", toNs: "250" };
  const bucket = { fromNs: "100", toNs: "200" };
  const span = { fromNs: "120", toNs: "260", service: "" };
  expect(profileScope(scope, { bucket, span })).toEqual({ ...scope, toNs: "200" });
  expect(() => profileScope(scope, { span: { ...span, service: "inventory" } })).toThrow(
    /service/u,
  );
});

test("trace reads intersect partial buckets without including the next nanosecond", () => {
  const trace = "0123456789abcdef0123456789abcdef";
  const focus = { trace, bucket: { fromNs: "100", toNs: "200" } };
  const scope = { org: 1, fromNs: "130", toNs: "250" };
  expect(sqlFocus("SELECT count(*) FROM logs", focus, scope)).toEqual({
    trace,
    fromNs: "130",
    toNs: "199",
  });
  expect(sqlFocus("SELECT * FROM spans LIMIT 1", focus, { ...scope, toNs: "170" })).toEqual({
    trace,
    fromNs: "130",
    toNs: "170",
  });
  expect(sqlFocus("SELECT time_bucket(ts, '1 minute') FROM metrics", focus, scope)).toEqual({});
});

test("identical queries share a read until the last consumer leaves; cancelled replies cannot win", async () => {
  const requests: { signal: AbortSignal; resolve: (rows: Rows) => void }[] = [];
  let answers: Answer[] = [];
  const reads = refreshes(
    (_, signal) =>
      new Promise((resolve) => {
        requests.push({ signal, resolve });
      }),
    (next) => {
      answers = [...next.values()];
    },
  );
  const second = { ...panel, id: "other", title: "Other" };
  reads.update([panel, second]);
  reads.update([second]);
  expect(requests).toHaveLength(1);
  expect(requests[0]?.signal.aborted).toBe(false);
  reads.update([second], true);
  expect(requests[0]?.signal.aborted).toBe(true);
  requests[1]?.resolve(result);
  await Promise.resolve();
  requests[0]?.resolve({ ...result, truncated: true });
  await Promise.resolve();
  expect(answers).toEqual([{ loading: false, data: result }]);
  reads.update([]);
  expect(requests[1]?.signal.aborted).toBe(true);
  expect(answers).toEqual([]);
});

test("transient errors keep stale data but a denial clears every panel", async () => {
  let status = 200;
  let answers: Answer[] = [];
  const reads = refreshes(
    () =>
      status === 200
        ? Promise.resolve(result)
        : Promise.reject(new ApiError(status, "unavailable")),
    (next) => {
      answers = [...next.values()];
    },
  );
  const panels = [panel, { ...panel, sql: "select * from metrics", id: "other" }];
  for (status of [200, 503, 403]) {
    reads.update(panels, true);
    await Promise.resolve();
    expect(answers).toHaveLength(2);
    for (const answer of answers) {
      expect(answer.data).toBe(status === 403 ? undefined : result);
      expect(answer.error).toBe(
        status === 200 ? undefined : status === 403 ? "Source no longer available" : "unavailable",
      );
    }
  }
});

test("adjacent nanoseconds and integer IDs survive both transports and half-open trace selection", () => {
  const trace = "0123456789abcdef0123456789abcdef";
  const columns = [
    { name: "ts", type: "timestamp" },
    { name: "trace_id", type: "string" },
    { name: "id", type: "uint64" },
  ];
  const values = [
    `[1797074000000000000,"${trace}",9007199254740992]`,
    `[1797074000000000001,"${trace}",9007199254740993]`,
    "[1797074000000000000,null,1]",
  ];
  const local = decodeRows(
    `{"columns":${JSON.stringify(columns)},"rows":[${values.join(",")}]}`,
    true,
  );
  const hosted = decodeRows(
    [
      JSON.stringify({ type: "meta", schema_version: 1, columns }),
      ...values.map((row) => `{"type":"row","values":${row}}`),
    ].join("\n"),
    false,
  );
  expect(hosted).toEqual(local);
  expect(local.rows[1]).toEqual(["1797074000000000001", trace, "9007199254740993"]);
  const focus = { bucket: { fromNs: "1797074000000000000", toNs: "1797074000000000001" } };
  expect(pick(focus, local, 2, "")).toBe(focus);
  expect(narrow(local, pick(focus, local, 0, "")).rows).toEqual([
    [focus.bucket.fromNs, trace, "9007199254740992"],
  ]);
});
