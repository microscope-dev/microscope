import { readFileSync } from "node:fs";
import path from "node:path";

import { describe, expect, test } from "vitest";

import type { Tree } from "../src/dashboards/model";
import { treeSlice } from "../src/dashboards/packages/tree";
import { formatDurationNs, formatSignedValue, formatValue } from "../src/time/format";
import { decodeAnswer, encodeValue, visualizerNames } from "../src/visualize/protocol";

const WASM_BYTES = readFileSync(path.join(import.meta.dirname, "../generated/visualizers.wasm"));
const WASM_MODULE = new WebAssembly.Module(WASM_BYTES);
const PROFILE_INDEX = visualizerNames(WASM_MODULE).indexOf("profile");
const SERIES_INDEX = visualizerNames(WASM_MODULE).indexOf("series");
const SUMMARY_INDEX = visualizerNames(WASM_MODULE).indexOf("summary");

const PALETTE = {
  ink: "#111111",
  ink2: "#555555",
  ink3: "#777777",
  paper: "#ffffff",
  surface: "#ffffff",
  line: "#cccccc",
  accent: "#3366cc",
  changed: "#ff8800",
  good: "#117733",
  bad: "#aa2211",
  series: ["#3366cc", "#d97b1c", "#3b8f4e", "#c9a21b", "#8a54c2", "#1c97a0", "#d977a8", "#6a5a3a"],
  heat: ["#eeeeff", "#ccccdd"],
};

function runVisualizer(
  which: number,
  input: unknown,
  width: number,
  height: number,
  rowCount: number,
) {
  const encoded = encodeValue({
    input,
    context: {
      previous: null,
      paths: { rows: "rows" },
      width,
      height,
      theme: "light",
      palette: PALETTE,
      zones: [],
    },
    state: { controls: {}, selected: null },
  });
  const instance = new WebAssembly.Instance(WASM_MODULE, {});
  const exports = instance.exports as {
    memory: WebAssembly.Memory;
    reserve: (n: number) => number;
    draw: (idx: number) => bigint;
  };
  const ptr = exports.reserve(encoded.byteLength) >>> 0;
  new Uint8Array(exports.memory.buffer, ptr, encoded.byteLength).set(encoded);
  const packed = BigInt.asUintN(64, exports.draw(which));
  const outPtr = Number(packed >> 32n);
  const outLen = Number(packed & 0xffff_ffffn);
  const answer = decodeAnswer(
    new Uint8Array(exports.memory.buffer, outPtr, outLen).slice(),
    rowCount,
  );
  if (answer.kind === "error") throw new Error(answer.message);
  return answer.visualization;
}

function drawProfile(tree: Tree, mark: "flame" | "functions" | "comparison") {
  const slice = treeSlice(mark, tree, 640, 0, 120);
  return runVisualizer(
    PROFILE_INDEX,
    { ...slice, height: 120, projection: mark },
    640,
    120,
    slice.rows.length,
  );
}

describe("shared duration and number formatters", () => {
  test("formats nanosecond durations with human-readable units", () => {
    expect(formatDurationNs(0)).toBe("0 ms");
    expect(formatDurationNs(42)).toBe("42 ns");
    expect(formatDurationNs(500_000)).toBe("500 µs");
    expect(formatDurationNs(2_500_000)).toBe("2.5 ms");
    expect(formatDurationNs(100_000_000)).toBe("100 ms");
    expect(formatDurationNs(1_500_000_000)).toBe("1.5 s");
    expect(formatDurationNs(2_065_273_300)).toBe("2.07 s");
    expect(formatDurationNs(8_299_784_396)).toBe("8.3 s");
    expect(formatDurationNs(60_000_000_000)).toBe("1m");
    expect(formatDurationNs(884_762_482_917)).toBe("14m 45s");
    expect(formatDurationNs(3_600_000_000_000)).toBe("1h");
    expect(formatDurationNs(5_400_000_000_000)).toBe("1h 30m");
    expect(formatDurationNs(-884_762_482_917)).toBe("-14m 45s");
  });

  test("formats values and signed deltas across units", () => {
    expect(formatValue(884_762_482_917, "nanoseconds")).toBe("14m 45s");
    expect(formatValue(500, "us")).toBe("500 µs");
    expect(formatValue(2_065.2733, "ms")).toBe("2.07 s");
    expect(formatValue(7_822.524624, "milliseconds")).toBe("7.82 s");
    expect(formatValue(1_234, "samples")).toBe("1,234");
    expect(formatValue(2 * 1024 * 1024, "bytes")).toBe("2 MiB");
    expect(formatSignedValue(2_065_273_300, "nanoseconds")).toBe("+2.07 s");
    expect(formatSignedValue(-8_299_784_396, "nanoseconds")).toBe("-8.3 s");
    expect(formatSignedValue(0, "nanoseconds")).toBe("0 ms");
  });

  test("profile visualizer formats millisecond, microsecond, second, and byte units", () => {
    const drawUnit = (unit: string, self: number, inclusive: number) =>
      drawProfile(
        {
          kind: "tree",
          unit,
          truncated: false,
          frames: [{ key: '["root"]', name: "work", parent: null, depth: 0, self, inclusive }],
        },
        "flame",
      );

    const ms = drawUnit("ms", 0, 7_822.524624);
    expect(ms.caption).toBe("Inclusive: 7.82 s");
    const msTexts = ms.shapes.filter((shape) => shape.type === "text").map((shape) => shape.text);
    expect(msTexts.some((text) => text.includes("0 ms self") && text.includes("7.82 s incl"))).toBe(
      true,
    );

    const us = drawUnit("microseconds", 250, 1_500);
    expect(us.caption).toBe("Inclusive: 1.5 ms");

    const sec = drawUnit("seconds", 0.5, 2.25);
    expect(sec.caption).toBe("Inclusive: 2.25 s");

    const bytes = drawUnit("bytes", 4096, 2 * 1024 * 1024);
    expect(bytes.caption).toBe("Inclusive: 2 MiB");
  });

  test("profile visualizer formats captions and row costs with clean units instead of raw ms floats", () => {
    const tree: Tree = {
      kind: "tree",
      unit: "nanoseconds",
      truncated: false,
      frames: [
        {
          key: '["root"]',
          name: "handleRequest",
          parent: null,
          depth: 0,
          self: 2_065_273_300,
          inclusive: 884_762_482_917,
          baseline: 8_299_784_396,
        },
      ],
    };

    const flame = drawProfile(tree, "flame");
    expect(flame.caption).toBe("Inclusive: 14m 45s");
    const flameTexts = flame.shapes
      .filter((shape) => shape.type === "text")
      .map((shape) => shape.text);
    expect(flameTexts.some((text) => text.includes("2.07 s self"))).toBe(true);
    expect(flameTexts.some((text) => text.includes("14m 45s incl"))).toBe(true);
    expect(flameTexts.join(" ")).not.toContain("884762");

    const fns = drawProfile(tree, "functions");
    expect(fns.caption).toBe("Self / inclusive: 14m 45s");
    const fnTexts = fns.shapes.filter((shape) => shape.type === "text").map((shape) => shape.text);
    expect(fnTexts.some((text) => text.includes("2.07 s"))).toBe(true);

    const cmp = drawProfile(tree, "comparison");
    expect(cmp.caption).toBe("Inclusive Δ: 8.3 s → 14m 45s");
  });

  test("series and summary visualizers format ms, us, s, and byte units consistently", () => {
    const drawSeries = (unit: string, values: number[]) =>
      runVisualizer(
        SERIES_INDEX,
        {
          projection: "line",
          height: 160,
          extent: values.length - 1,
          stride: 1,
          units: { time: "ns", value: unit },
          rows: values.map((value, i) => ({ time: i, x: i, value })),
        },
        400,
        160,
        values.length,
      );

    expect(drawSeries("ms", [0.5, 2500]).caption).toContain("Latest 2.5 s, min 500 µs, max 2.5 s");
    expect(drawSeries("us", [500, 1500]).caption).toContain(
      "Latest 1.5 ms, min 500 µs, max 1.5 ms",
    );
    expect(drawSeries("seconds", [0.002, 1.5]).caption).toContain(
      "Latest 1.5 s, min 2 ms, max 1.5 s",
    );
    expect(drawSeries("bytes", [512, 2 * 1024 * 1024]).caption).toContain(
      "Latest 2 MiB, min 512 B, max 2 MiB",
    );

    const drawStat = (unit: string, exact: number) => {
      const viz = runVisualizer(
        SUMMARY_INDEX,
        {
          projection: "stat",
          height: 120,
          rowCount: 1,
          exact,
          valueLabel: "metric",
          units: { value: unit },
          rows: [{ value: exact }],
        },
        300,
        120,
        1,
      );
      return viz.shapes.filter((shape) => shape.type === "text").map((shape) => shape.text);
    };

    expect(drawStat("ms", 2500)).toContain("2.5 s");
    expect(drawStat("us", 1500)).toContain("1.5 ms");
    expect(drawStat("s", 0.005)).toContain("5 ms");
    expect(drawStat("bytes", 2 * 1024 * 1024)).toContain("2 MiB");
    expect(drawStat("B", 4096)).toContain("4 KiB");
  });
});
