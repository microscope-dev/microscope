import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import {
  decode,
  encode,
  filters,
  flag,
  int,
  oneOf,
  text,
  type TimeRange,
  timeRange,
} from "../src/url";

const SCHEMA = {
  q: text(),
  page: int(1, 1, 500),
  tab: oneOf(["flame", "functions", "tree"], "flame"),
  live: flag(),
  range: timeRange({ kind: "relative", seconds: 3_600 }),
  filter: filters(),
};

// Any valid text, weighted toward characters that mean something in a URL or a filter.
// "binary" units cover all code points but never lone surrogates, which no real URL carries.
const anyText = fc.string({
  unit: fc.oneof(
    fc.constantFrom(",", ":", "%", "=", "&", "+", "?", "#", " ", "/"),
    fc.string({ unit: "binary", minLength: 1, maxLength: 1 }),
  ),
});

const anyRange: fc.Arbitrary<TimeRange> = fc.oneof(
  fc.constant<TimeRange>({ kind: "today" }),
  fc
    .integer({ min: 1, max: 999_999_999 })
    .map((seconds): TimeRange => ({ kind: "relative", seconds })),
  fc
    .tuple(fc.integer({ min: 0, max: 1e14 }), fc.integer({ min: 1, max: 1e14 }))
    .map(([startMs, width]): TimeRange => ({ kind: "absolute", startMs, endMs: startMs + width })),
);

const anyValues = fc.record({
  q: anyText,
  page: fc.integer({ min: 1, max: 500 }),
  tab: fc.constantFrom("flame" as const, "functions" as const, "tree" as const),
  live: fc.boolean(),
  range: anyRange,
  filter: fc.array(fc.record({ key: anyText.filter((key) => key !== ""), value: anyText })),
});

describe("URL query codecs", () => {
  test("every value survives a trip through a URL", () => {
    fc.assert(
      fc.property(anyValues, (values) => {
        const search = encode(SCHEMA, values);
        // The browser hands pages back whatever it parsed out of the full URL.
        const url = new URL(`https://microscope.dev/app/dashboards${search}`);
        expect(decode(SCHEMA, url.search)).toEqual(values);
      }),
    );
  });

  test("leaves defaults out of the URL so shared links stay short", () => {
    expect(
      encode(SCHEMA, {
        q: "",
        page: 1,
        tab: "flame",
        live: false,
        range: { kind: "relative", seconds: 3_600 },
        filter: [],
      }),
    ).toBe("");
    expect(encode(SCHEMA, { range: { kind: "relative", seconds: 900 } })).toBe("?range=15m");
    expect(encode(SCHEMA, { range: { kind: "relative", seconds: 90 } })).toBe("?range=90s");
    expect(encode(SCHEMA, { range: { kind: "relative", seconds: 172_800 } })).toBe("?range=2d");
    expect(encode(SCHEMA, { range: { kind: "today" } })).toBe("?range=today");
  });

  test("keeps parameters another part of the page owns", () => {
    expect(encode(SCHEMA, { page: 3 }, "?frame=main&page=2")).toBe("?frame=main&page=3");
    expect(encode(SCHEMA, { page: 1 }, "?frame=main&page=2")).toBe("?frame=main");
  });

  test("writes the same URL for the same state, whatever order it was set in", () => {
    expect(encode(SCHEMA, { tab: "tree", page: 2 }, "?z=1&live=1")).toBe(
      encode(SCHEMA, { page: 2, tab: "tree" }, "?live=1&z=1"),
    );
  });

  test("reads any hand-edited query without throwing, falling back to defaults", () => {
    fc.assert(
      fc.property(
        fc.dictionary(
          fc.constantFrom("q", "page", "tab", "live", "range", "filter", "other"),
          anyText,
        ),
        (raw) => {
          const decoded = decode(SCHEMA, new URLSearchParams(raw));
          // Whatever was read writes back and reads again as the same state.
          expect(decode(SCHEMA, encode(SCHEMA, decoded))).toEqual(decoded);
        },
      ),
    );
  });

  test("rejects values outside what each codec allows", () => {
    const bad = decode(SCHEMA, "?page=0&tab=Flame&live=true&range=5000-5000&filter=env,prod");
    expect(bad).toEqual(decode(SCHEMA, ""));
    expect(decode(SCHEMA, "?page=501").page).toBe(1);
    expect(decode(SCHEMA, "?page=1e2").page).toBe(1);
    expect(decode(SCHEMA, "?range=0m").range).toEqual({ kind: "relative", seconds: 3_600 });
    expect(decode(SCHEMA, "?filter=%25zz:1").filter).toEqual([]);
    expect(decode(SCHEMA, "?filter=:prod").filter).toEqual([]);
  });

  test("reads filters with the characters it escapes", () => {
    const filter = [
      { key: "a,b", value: "c:d" },
      { key: "100%", value: "" },
    ];
    expect(decode(SCHEMA, encode(SCHEMA, { filter })).filter).toEqual(filter);
  });
});
