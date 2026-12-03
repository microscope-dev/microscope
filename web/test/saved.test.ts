import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import { close, dock, type Layout, panesOf, type Zone } from "../src/dock/layout";
import { layoutForm, lookOf, scopeOf } from "../src/fleet/saved";
import { type Compare, REFRESH, type Scope, viewScope } from "../src/fleet/scope";
import { PANE, PRESETS, VIEW } from "../src/fleet/view";
import type { TimeRange } from "../src/url";

const PANES = Object.values(PANE);
const ZONES: readonly Zone[] = ["left", "right", "top", "bottom", "center"];

/** Layouts a person can reach by dragging and closing tabs in the fleet workspace. */
const anyLayout: fc.Arbitrary<Layout> = fc
  .tuple(
    fc.constantFrom(...PRESETS.map((each) => each.layout)),
    fc.array(
      fc.oneof(
        fc.record({
          op: fc.constant("dock" as const),
          pane: fc.constantFrom(...PANES),
          target: fc.constantFrom(...PANES),
          zone: fc.constantFrom(...ZONES),
        }),
        fc.record({ op: fc.constant("close" as const), pane: fc.constantFrom(...PANES) }),
      ),
      { maxLength: 8 },
    ),
  )
  .map(([start, ops]) => {
    let layout = start;
    for (const step of ops) {
      const next =
        step.op === "dock"
          ? dock(layout, step.pane, step.target, step.zone)
          : close(layout, step.pane);
      // The workspace never saves a layout with every pane closed.
      if (panesOf(next).length > 0) {
        layout = next;
      }
    }
    return layout;
  });

const anyText = fc.string({ minLength: 1, maxLength: 12 });
const anyFilters = fc.array(fc.record({ key: anyText, value: anyText }), { maxLength: 4 });
// Services' shortest window is a minute, and a saved window never holds less.
const anyRange: fc.Arbitrary<TimeRange> = fc.oneof(
  fc
    .integer({ min: 60, max: 366 * 86_400 })
    .map((seconds): TimeRange => ({ kind: "relative", seconds })),
  fc
    .tuple(fc.integer({ min: 0, max: 1e13 }), fc.integer({ min: 1, max: 1e10 }))
    .map(([startMs, width]): TimeRange => ({ kind: "absolute", startMs, endMs: startMs + width })),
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

const anyScope: fc.Arbitrary<Scope> = fc
  .record({
    org: fc.nat({ max: 1e9 }),
    range: anyRange,
    filter: anyFilters,
    fn: fc.oneof(fc.constant(""), anyText),
    cmp: anyCompare,
    base: anyFilters,
    baseRange: fc.option(anyRange, { nil: null }),
    refresh: fc.constantFrom(...REFRESH),
  })
  // Only a custom baseline has its own filters and window.
  .map((scope) =>
    scope.cmp.kind === "custom" ? scope : Object.assign(scope, { base: [], baseRange: null }),
  );

describe("saved views", () => {
  test("every reachable layout and its pane settings survive a save and reopen", () => {
    fc.assert(
      fc.property(
        anyLayout,
        fc.constantFrom("top" as const, "bottom" as const),
        anyText,
        (layout, tree, bd) => {
          const look = lookOf(layoutForm({ layout, tree, bd }));
          expect(VIEW.layout.format(look.layout)).toBe(VIEW.layout.format(layout));
          if (panesOf(layout).includes(PANE.tree)) {
            expect(look.tree).toBe(tree);
          }
          if (panesOf(layout).includes(PANE.breakdown)) {
            expect(look.bd).toBe(bd);
          }
        },
      ),
    );
  });

  test("every scope survives a save and reopen", () => {
    fc.assert(
      fc.property(anyScope, (scope) => {
        expect(scopeOf(viewScope(scope), scope.org)).toEqual(scope);
      }),
    );
  });

  test("a saved layout has the ids and links services checks", () => {
    const form = layoutForm({ layout: PRESETS[0].layout, tree: "top", bd: "service.version" });
    const inner = form.layout as Record<string, unknown>;
    expect(form.version).toBe(3);
    expect(Object.keys(inner.panes as object)).toStrictEqual(["p0", "p1", "p2", "p3", "p4", "p5"]);
    expect(inner.links).toStrictEqual({ l0: { scope: "bar" } });
    expect(inner.focused).toBe("g0");
    expect(inner.next).toBe(6);
  });

  test("services' built-in fleet overview opens with the panes this workspace has", () => {
    const builtin = {
      version: 3,
      layout: {
        root: {
          type: "split",
          id: "s0",
          axis: "column",
          children: [
            { weight: 0.34, node: { type: "group", id: "g0", tabs: ["p0"], active: "p0" } },
            {
              weight: 0.66,
              node: { type: "group", id: "g1", tabs: ["p1", "p9"], active: "p1" },
            },
          ],
        },
        panes: {
          p0: { kind: "fleet-over-time", key: "l0", params: {} },
          p1: { kind: "fleet-flame", key: "l0", params: {} },
          p9: { kind: "profile", key: "l0", params: {} },
        },
      },
    };
    expect(VIEW.layout.format(lookOf(builtin).layout)).toBe("_c340.660-o-f");

    // A group holding only panes from elsewhere goes, and the rest of the layout stays.
    const elsewhere = structuredClone(builtin);
    elsewhere.layout.root.children.push({
      weight: 0.5,
      node: { type: "group", id: "g2", tabs: ["p9"], active: "p9" },
    });
    expect(VIEW.layout.format(lookOf(elsewhere).layout)).toBe("_c340.660-o-f");
    expect(lookOf({ nonsense: true }).layout).toBe(VIEW.layout.fallback);
  });

  test("a window frozen by services in nanoseconds opens at the nearest milliseconds", () => {
    const scope = scopeOf(
      {
        time_range: {
          kind: "absolute",
          // What JSON.parse makes of services' exact i64 nanoseconds.
          start_time: Number("1764000000123456789"),
          end_time: Number("1764000060000600000"),
        },
      },
      0,
    );
    expect(scope.range).toStrictEqual({
      kind: "absolute",
      startMs: 1_764_000_000_123,
      endMs: 1_764_000_060_001,
    });
  });
});
