import * as fc from "fast-check";
import { afterEach, expect, test } from "vitest";

import {
  best,
  chartsFor,
  mapField,
  problems,
  sameQuery,
  withMark,
} from "../src/dashboards/editor/charts";
import { guides } from "../src/dashboards/editor/guide";
import { origins } from "../src/dashboards/editor/Schema";
import type { Rows } from "../src/dashboards/model";
import { refresh } from "../src/dashboards/packages";
import { encodeSimpleAnswer, staticVisualizerWasm } from "./wasm-fixtures";

/** Columns are written `name:type`. */
function rows(schema: string, values: Rows["rows"] = []): Rows {
  const columns = schema.split(" ").map((each) => {
    const [name = "", type = "string"] = each.split(":");
    return { name, type };
  });
  return { kind: "rows", columns, rows: values, truncated: false };
}
afterEach(() => {
  refresh([]);
});

test("a query is the same however it is laid out", () => {
  expect(sameQuery("SELECT a,b FROM t", " SELECT a, b\nFROM   t\n")).toBe(true);
  expect(sameQuery("SELECT 'a  b'", "SELECT 'a b'")).toBe(false);
  expect(sameQuery("SELECT 'it''s  a'", "SELECT 'it''s a'")).toBe(false);
  expect(sameQuery("SELECT a -- b\n, c", "SELECT a -- b , c")).toBe(false);
  expect(sameQuery("SELECT a", "SELECT b")).toBe(false);
});

test("only the space between words can differ in the same query", () => {
  const word = fc.constantFrom<string>(
    "SELECT",
    "a",
    "'x  y'",
    "'it''s'",
    "FROM",
    "t",
    "(",
    ")",
    "12",
  );
  const space = fc.constantFrom(" ", "\n", "  ", "\t\n");
  const query = fc.array(fc.tuple(word, space, space), { minLength: 1, maxLength: 12 });
  fc.assert(
    fc.property(query, fc.nat(), (parts, at) => {
      const text = (gap: 1 | 2) => parts.map((part) => part[0] + part[gap]).join("");
      expect(sameQuery(text(1), text(2))).toBe(true);
      const changed = parts.with(at % parts.length, ["other", " ", " "]);
      expect(sameQuery(text(1), changed.map((part) => part[0] + part[1]).join(""))).toBe(false);
    }),
  );
});

test("a chart that cannot draw a query says which column it needs", () => {
  const logs = rows("ts:timestamp body:string");
  expect(problems("logs", logs)).toEqual(["Severity needs the log level column, severity"]);
  expect(problems("line", logs)).toEqual(["Value needs a number, like count(*) AS value"]);
  expect(problems("table", logs)).toEqual([]);
  expect(problems("line", rows("t:timestamp a:int b:int"))).toEqual(["Choose the value column"]);
  expect(problems({ mark: "line", fields: { value: "gone" } }, logs)).toEqual([
    "Value uses gone, which this query does not return",
  ]);
  expect(problems({ mark: "line", fields: { value: "body" } }, logs)).toEqual([
    "Value needs a number, and body is string",
  ]);
  expect(problems("latency", rows("t:timestamp value:float"))).toEqual([
    "Value needs milliseconds, like quantile(0.95, duration) / 1000000 AS ms",
  ]);
  expect(problems("stat", rows("n:int", [[1], [2]]))).toEqual(["Aggregate to one row"]);
  expect(problems("stat", rows("n:int", [[1]]))).toEqual([]);
});

test("the best chart uses the most columns", () => {
  expect(best(rows("ts:timestamp severity:severity body:string"))).toBe("logs");
  expect(best(rows("t:timestamp value:int", [[1, 2]]))).toBe("line");
  expect(best(rows("name:string requests:int"))).toBe("ranked");
  expect(best(rows("t:timestamp bucket_ms:float count:int"))).toBe("heatmap");
  expect(best(rows("ts:timestamp trace_id:trace_id name:string duration:duration"))).toBe("traces");
  expect(best(rows("n:int", [[1]]))).toBe("stat");
  expect(best(rows("name:string p50:duration p99:duration"))).toBe("table");
});

test("someone's own visualizer is offered but never chosen for them", () => {
  const wasm = staticVisualizerWasm("team/mine", encodeSimpleAnswer({ width: 10, height: 10 }));
  refresh([{ file: "mine.wasm", wasm }]);
  expect(chartsFor(false)).toContain("team/mine");
  expect(chartsFor(true)).toContain("team/mine");
  expect(best(rows("ts:timestamp trace_id:trace_id name:string duration:duration"))).toBe("traces");
  refresh([]);
});

test("choosing the column a role finds by itself leaves it unmapped", () => {
  const { columns } = rows("ts:timestamp a:int b:int");
  const mapped = mapField("line", "value", "b", columns);
  expect(mapped).toEqual({ mark: "line", fields: { value: "b" } });
  expect(mapField(mapped, "time", "ts", columns)).toEqual(mapped);
  expect(mapField(mapped, "value", "", columns)).toBe("line");
  const sized = { mark: "line", fields: { value: "b" }, panelHeight: 300 };
  expect(mapField(sized, "value", "", columns)).toEqual({ mark: "line", panelHeight: 300 });
});

test("changing the chart keeps the columns both use", () => {
  const line = { mark: "line", fields: { time: "t", value: "b" } };
  expect(withMark(line, "bars")).toEqual({ ...line, mark: "bars" });
  expect(withMark(line, "stat")).toEqual({ mark: "stat", fields: { value: "b" } });
  expect(withMark(line, "table")).toBe("table");
  expect(withMark(line, "missing/one@1")).toBe(line);
});

test("every SQL chart has an example", () => {
  for (const id of chartsFor(false)) expect(guides[id as keyof typeof guides].sql).toBeTruthy();
});

test("columns that most tables describe the same way are origins", () => {
  const table = (name: string, columns: string[]) => ({
    name,
    columns: columns.map((each) => ({ name: each, type: "string", description: `The ${each}` })),
  });
  const tables = [
    table("a", ["host", "body", "id"]),
    table("b", ["host", "kind", "id"]),
    table("c", ["host", "kind"]),
    table("d", ["value"]),
  ];
  expect(origins(tables)).toEqual(new Set(["host"]));
  expect(origins(tables.slice(0, 1))).toEqual(new Set());
});
