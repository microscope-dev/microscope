import { readFileSync } from "node:fs";
import path from "node:path";

import * as fc from "fast-check";
import { describe, expect, test } from "vitest";

import {
  decodeAnswer,
  isSelectPath,
  isVisualizerName,
  visualizerNames,
} from "../src/visualize/protocol";
import { VisualizationError } from "../src/visualize/visualization";

const FIXTURES_PATH = path.resolve(
  import.meta.dirname,
  "../../crates/microscope-visual/fixtures/visual-v1.txt",
);

function decodeHex(hex: string): Uint8Array {
  expect(hex.length % 2).toBe(0);
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

describe("microscope_visual_v1 TypeScript decoder parity", () => {
  test("accepts and refuses the exact same shared fixtures as Rust", () => {
    const text = readFileSync(FIXTURES_PATH, "utf8");
    let count = 0;
    for (const rawLine of text.split(/\r?\n/u)) {
      const line = rawLine;
      if (!line || line.startsWith("#")) continue;
      const [name, verdict, rowsText, hex = ""] = line.split("\t");
      expect(verdict).toBeDefined();
      const rowCount = rowsText === "none" ? undefined : Number(rowsText);
      const bytes = decodeHex(hex);
      if (verdict === "accept") {
        expect(() => decodeAnswer(bytes, rowCount), `fixture ${name}`).not.toThrow();
      } else {
        expect(() => decodeAnswer(bytes, rowCount), `fixture ${name}`).toThrow(VisualizationError);
      }
      count += 1;
    }
    expect(count).toBeGreaterThanOrEqual(25);
  });

  test("custom section reader parses microscope.visualizers", () => {
    const secName = new TextEncoder().encode("microscope.visualizers");
    const payload = new TextEncoder().encode("pool\nroutes\n");
    const wasm = new Uint8Array([
      0x00,
      0x61,
      0x73,
      0x6d,
      0x01,
      0x00,
      0x00,
      0x00,
      0x00,
      1 + secName.length + payload.length,
      secName.length,
      ...secName,
      ...payload,
    ]);
    const mod = new WebAssembly.Module(wasm);
    expect(visualizerNames(mod)).toEqual(["pool", "routes"]);
    expect(isVisualizerName("team/threshold")).toBe(true);
    expect(isVisualizerName("BadName")).toBe(false);
    expect(isSelectPath("pool[3].route")).toBe(true);
    expect(isSelectPath("rows[-1]")).toBe(false);
  });

  test("never throws anything other than VisualizationError on arbitrary bytes", () => {
    fc.assert(
      fc.property(
        fc.uint8Array({ maxLength: 512 }),
        fc.option(fc.nat({ max: 1000 }), { nil: undefined }),
        (bytes, rows) => {
          try {
            decodeAnswer(bytes, rows);
          } catch (error) {
            expect(error).toBeInstanceOf(VisualizationError);
          }
        },
      ),
      { numRuns: 1000 },
    );
  });
});
