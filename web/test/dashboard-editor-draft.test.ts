import { readFile } from "node:fs/promises";

import * as fc from "fast-check";
import { expect, test, vi } from "vitest";

import { arrange, command } from "../src/dashboards/editor/draft";
import type { Dashboard } from "../src/dashboards/model";
import { parseDashboard } from "../src/dashboards/validate";

test("duplicate and remove preserve other panels through a validator round trip", async () => {
  const wasm = await readFile(new URL("../generated/microscope.wasm", import.meta.url));
  vi.stubGlobal("fetch", () => Promise.resolve(new Response(wasm)));
  try {
    await fc.assert(
      fc.asyncProperty(
        fc.array(fc.integer({ min: 1, max: 12 }), { minLength: 1, maxLength: 24 }),
        fc.nat(),
        fc.string(),
        async (widths, seed, setting) => {
          const board: Dashboard = {
            version: 1,
            title: "Test",
            panels: widths.map((width, i) => ({
              id: `panel-${i + 1}`,
              title: `Title ${i}`,
              width,
              sql: "SELECT * FROM logs",
              view: { mark: "future", setting },
            })),
          };
          const i = seed % widths.length;
          const item = board.panels[i];
          if (!item) throw new Error("Missing generated panel");
          const before = JSON.stringify(board);
          const copy = arrange(board, item, "duplicate");
          const parsed = await parseDashboard(JSON.stringify(copy));
          expect(parsed).toStrictEqual(copy);
          const duplicate = parsed.panels[i + 1];
          if (!duplicate) throw new Error("Missing duplicate");
          expect(duplicate).toEqual({
            ...item,
            id: `panel-${widths.length + 1}`,
            title: `${item.title} (copy)`,
          });
          expect(arrange(parsed, duplicate, "remove")).toEqual(board);
          expect(JSON.stringify(board)).toBe(before);
        },
      ),
    );
  } finally {
    vi.unstubAllGlobals();
  }
});

test("CLI preserves SQL literals and exact bounds", () => {
  expect(
    command("SELECT count(*) FROM logs", {
      kind: "cloud",
      inputs: [],
      name: "checkout",
      scope: { org: 7, project: 11, environment: "staging", service: "checkout", seconds: 900 },
    }),
  ).toBe(
    "microscope sql --org 7 --project 11 --service='checkout' --environment='staging' --since 900s -- 'SELECT count(*) FROM logs'",
  );
  expect(
    command(
      "SELECT 'abc'",
      { kind: "run", inputs: [], name: "run", scope: { org: 0, fromNs: "1234567890123456789" } },
      "checkout",
    ),
  ).toBe("microscope sql --run='checkout' --from '1234567890123456789' -- 'SELECT '\\''abc'\\'''");
  // The latest run needs no flag, and a personal scope has only --remote to pick the server.
  expect(command("SELECT 1", { kind: "run", inputs: [], name: "run", scope: { org: 0 } })).toBe(
    "microscope sql -- 'SELECT 1'",
  );
  expect(
    command("SELECT 1", { kind: "cloud", inputs: [], name: "Personal", scope: { org: 0 } }),
  ).toBe("microscope sql --remote -- 'SELECT 1'");
});
