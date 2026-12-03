import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { type Compare, REFRESH, SCOPE, type Scope, viewScope } from "../src/fleet/scope";
import { decode, encode, type TimeRange } from "../src/url";

// Weighted toward characters that mean something in a URL or a filter.
const anyText = fc.string({
  unit: fc.oneof(
    fc.constantFrom(",", ":", "%", "=", "&", "+", "?", "#", " ", "/", "-"),
    fc.string({ unit: "binary", minLength: 1, maxLength: 1 }),
  ),
});

const anyRange: fc.Arbitrary<TimeRange> = fc.oneof(
  fc
    .integer({ min: 1, max: 999_999_999 })
    .map((seconds): TimeRange => ({ kind: "relative", seconds })),
  fc
    .tuple(fc.integer({ min: 0, max: 1e14 }), fc.integer({ min: 1, max: 1e14 }))
    .map(([startMs, width]): TimeRange => ({ kind: "absolute", startMs, endMs: startMs + width })),
);

const anyFilters = fc.array(
  fc.record({ key: anyText.filter((key) => key !== ""), value: anyText }),
  { maxLength: 5 },
);

const anyCompare: fc.Arbitrary<Compare> = fc.oneof(
  fc.constant<Compare>({ kind: "none" }),
  fc.constant<Compare>({ kind: "previous_version" }),
  fc.constant<Compare>({ kind: "rest_of_group" }),
  fc.constant<Compare>({ kind: "custom" }),
  fc
    .integer({ min: 60, max: 366 * 86_400 })
    .map((seconds): Compare => ({ kind: "shift", seconds })),
);

const anyScope: fc.Arbitrary<Scope> = fc.record({
  org: fc.nat(),
  range: anyRange,
  filter: anyFilters,
  fn: anyText,
  cmp: anyCompare,
  base: anyFilters,
  baseRange: fc.option(anyRange, { nil: null }),
  refresh: fc.constantFrom(...REFRESH),
});

const urlOf = (scope: Partial<Scope>, current = "") =>
  new URL(`https://microscope.dev/app/profiler/live${encode(SCOPE, scope, current)}`);

describe("fleet scope in the URL", () => {
  test("every scope survives a trip through a URL", () => {
    fc.assert(
      fc.property(anyScope, (scope) => {
        expect(decode(SCOPE, urlOf(scope).search)).toEqual(scope);
      }),
    );
  });

  test("one change keeps the rest of the scope", () => {
    fc.assert(
      fc.property(anyScope, anyScope, (before, after) => {
        const start = urlOf(before).search;
        for (const name of Object.keys(SCOPE) as (keyof Scope)[]) {
          const changed = decode(SCOPE, urlOf({ [name]: after[name] }, start).search);
          expect(changed).toEqual({ ...before, [name]: after[name] });
        }
      }),
    );
  });

  test("a scope at its defaults leaves the URL bare", () => {
    expect(urlOf(decode(SCOPE, "")).search).toBe("");
  });

  test("values services would refuse fall back to the default", () => {
    const scope = decode(SCOPE, "cmp=shift-30s&baseRange=0-0&org=-1&refresh=2s");
    expect(scope.cmp).toStrictEqual({ kind: "none" });
    expect(scope.baseRange).toBeNull();
    expect(scope.org).toBe(0);
    expect(scope.refresh).toBe("1m");
  });
});

describe("fleet scope for services", () => {
  const base = decode(SCOPE, "");

  test("a custom baseline sends its own filters and window", () => {
    expect(
      viewScope({
        ...base,
        org: 7,
        filter: [{ key: "service.name", value: "checkout" }],
        fn: "parse_json",
        cmp: { kind: "custom" },
        base: [{ key: "service.version", value: "v1" }],
        baseRange: { kind: "absolute", startMs: 1_000, endMs: 2_000 },
      }),
    ).toStrictEqual({
      org_id: 7,
      filters: [{ dimension: "service.name", value: "checkout" }],
      time_range: { kind: "relative", duration_secs: 3_600 },
      refresh: "m1",
      compare: {
        kind: "custom",
        filters: [{ dimension: "service.version", value: "v1" }],
        time_range: { kind: "absolute", start_time: 1_000_000_000, end_time: 2_000_000_000 },
      },
      selection: { kind: "function", name: "parse_json" },
    });
  });

  test("each baseline kind reaches services by its name", () => {
    const sent = (cmp: Compare) => viewScope({ ...base, cmp }).compare;
    expect(sent({ kind: "none" })).toBeUndefined();
    expect(sent({ kind: "previous_version" })).toStrictEqual({ kind: "previous_version" });
    expect(sent({ kind: "rest_of_group" })).toStrictEqual({ kind: "rest_of_group" });
    expect(sent({ kind: "shift", seconds: 86_400 })).toStrictEqual({
      kind: "shift",
      offset_secs: 86_400,
    });
    // Without its own window, a custom baseline uses the scope's.
    expect(sent({ kind: "custom" })).toStrictEqual({ kind: "custom", filters: [] });
  });
});
