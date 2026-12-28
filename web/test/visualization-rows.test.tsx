import axe from "axe-core";
import { afterEach, expect, it, vi } from "vitest";

import { drawRows } from "../src/visualize/draw";
import { decodeAnswer } from "../src/visualize/protocol";
import { Sandbox } from "../src/visualize/sandbox";
import { VisualizationError } from "../src/visualize/visualization";
import { context, framed, wasmModule } from "./sandboxes";
import {
  encodeSimpleAnswer,
  hostileLoopWasm,
  type SimpleMark,
  staticVisualizerWasm,
} from "./wasm-fixtures";

const mounted: HTMLElement[] = [];
afterEach(() => {
  for (const element of mounted.splice(0)) {
    element.remove();
  }
  vi.unstubAllGlobals();
});

function rowsModule(width: number, dense: boolean, caption: string) {
  const marks: SimpleMark[] = [
    { kind: "rect", x: 0, y: 0, w: width, h: 16, select: "rows[0]" },
    { kind: "rect", x: 0, y: 20, w: width / 4, h: 20, select: "rows[1]" },
    { kind: "rect", x: width / 4, y: 20, w: width * 0.45, h: 20, select: "rows[2]" },
    { kind: "rect", x: width * 0.8, y: 20, w: width * 0.2, h: 20, select: "rows[3]" },
  ];
  if (dense) {
    for (let i = 0; i < 2001; i++) {
      marks.push({ kind: "rect", x: 0, y: 0, w: 1, h: 1, fill: [10, 20, 30, 255] });
    }
  } else {
    marks.push({ kind: "rect", x: 0, y: 0, w: width, h: 40, fill: [10, 20, 30, 255] });
  }
  return wasmModule(
    "rows",
    staticVisualizerWasm("rows", encodeSimpleAnswer({ width, height: 40, caption, marks })),
  );
}

function key(element: HTMLElement, value: string): void {
  element.dispatchEvent(new KeyboardEvent("keydown", { key: value, bubbles: true }));
}

it("loads a worker in the opaque frame served by Vite with wasm-unsafe-eval CSP", async () => {
  const url = "/visualizer-frame";
  const response = await fetch(url);
  expect(response.headers.get("content-security-policy")).toBe(
    "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'wasm-unsafe-eval'; worker-src blob:; frame-ancestors 'self'; base-uri 'none'; form-action 'none'",
  );
  expect((await response.text()).match(/<\/script>/gu)).toHaveLength(1);
  const sandbox = new Sandbox(url);
  try {
    const mod = rowsModule(400, false, "light 400");
    expect(
      (await sandbox.draw("rows", mod, { rows: [0, 1, 2, 3] }, context, { rowCount: 4 })).kind,
    ).toBe("visualization");
  } finally {
    sandbox.dispose();
  }
});

it.each([false, true])(
  "selects irregular intervals on a scaled visualization (dense: %s)",
  async (dense) => {
    const box = framed();
    vi.stubGlobal("devicePixelRatio", 2);
    const selected: (number | null)[] = [];
    const rows = [100, 101, 102, 103];
    const controller = new AbortController();
    for (const width of [200, 400]) {
      const theme = width === 200 ? "light" : "dark";
      document.documentElement.dataset.mode = theme;
      const mod = rowsModule(width, dense, `${theme} ${width}`);
      const frame = await drawRows(box, mod, { rows, dense }, width, {
        signal: controller.signal,
        rowCount: rows.length,
        label: (row) => `Event ${rows[row]}`,
        onSelect: (row) => selected.push(row),
      });
      if (!frame) throw new Error("missing frame");
      const { element } = frame;
      mounted.push(element);
      document.body.append(element);
      element.style.width = `${width / 2}px`;
      expect(frame.caption).toBe(`${theme} ${width}`);
      expect(element.tabIndex).toBe(0);
      expect(element.querySelector("[tabindex]")).toBeNull();
      const surface = element.querySelector(dense ? "canvas" : "svg");
      if (!surface) throw new Error("missing surface");
      if (surface instanceof HTMLCanvasElement) expect(surface.width).toBe(2 * width);
      element.focus();
      key(element, "ArrowDown");
      const option = element.querySelector("[role=option]");
      expect(option?.id).toBe(element.getAttribute("aria-activedescendant"));
      expect(option?.textContent).toBe("Event 102");
      key(element, "Enter");
      expect(option?.getAttribute("aria-selected")).toBe("true");
      const report = await axe.run(element, {
        runOnly: { type: "tag", values: ["wcag2a", "wcag2aa"] },
      });
      expect(report.violations.map((violation) => violation.id)).toEqual([]);
      key(element, "Escape");
      const { left, top } = surface.getBoundingClientRect();
      for (const [fraction, y] of [
        [0.25, 10],
        [0.7, 10],
        [0.75, 13],
        [0.5, 8],
      ] as const) {
        surface.dispatchEvent(
          new MouseEvent("click", {
            bubbles: true,
            clientX: left + (fraction * width) / 2,
            clientY: top + y,
          }),
        );
      }
      expect(selected.splice(0)).toEqual([2, null, 2]);
      element.remove();
    }
  },
);

it("resolves a shape selection against its original rows and restores by host key", async () => {
  const box = framed();
  const host: { id: number | null } = { id: null };
  for (const rows of [[102, 103], [101, 102, 103], [101]]) {
    const controller = new AbortController();
    const marks: SimpleMark[] = rows.map((_, i) => ({
      kind: "rect",
      x: 0,
      y: i * 20,
      w: 100,
      h: 20,
      fill: [50, 100, 150, 255],
      select: `rows[${i}]`,
    }));
    const mod = wasmModule(
      "events",
      staticVisualizerWasm("events", encodeSimpleAnswer({ width: 100, height: 60, marks })),
    );
    const frame = await drawRows(box, mod, { rows }, 100, {
      signal: controller.signal,
      rowCount: rows.length,
      label: (i) => String(rows[i]),
      selected: host.id === null ? null : rows.indexOf(host.id),
      onSelect: (i) => {
        host.id = i === null ? null : (rows[i] ?? null);
      },
    });
    if (!frame) throw new Error("missing frame");
    const { element } = frame;
    expect(element.querySelector("[tabindex]")).toBeNull();
    if (rows.length === 2) {
      key(element, "ArrowRight");
      key(element, " ");
      expect(host.id).toBe(103);
    }
    expect(element.querySelector('[aria-selected="true"]')?.textContent).toBe(
      rows.includes(103) ? "103" : undefined,
    );
    controller.abort();
    key(element, "Escape");
    expect(host.id).toBe(103);
  }
});

it("rejects out-of-range row references using the pre-draw row count", async () => {
  const box = framed();
  const badMod = wasmModule(
    "invalid",
    staticVisualizerWasm(
      "invalid",
      encodeSimpleAnswer({
        width: 10,
        height: 10,
        marks: [{ kind: "rect", x: 0, y: 0, w: 10, h: 10, select: "rows[1]" }],
      }),
    ),
  );
  expect((await box.draw("invalid", badMod, { rows: [1] }, context, { rowCount: 1 })).kind).toBe(
    "failed",
  );
  expect(() =>
    decodeAnswer(
      encodeSimpleAnswer({
        width: 10,
        height: 10,
        marks: [{ kind: "rect", x: 0, y: 0, w: 10, h: 10, select: "rows[1]" }],
      }),
      1,
    ),
  ).toThrow(VisualizationError);
  for (const select of ["rows[-1]", "rows[0] = 1", "f(x)"]) {
    expect(() =>
      decodeAnswer(
        encodeSimpleAnswer({
          width: 10,
          height: 10,
          marks: [{ kind: "rect", x: 0, y: 0, w: 10, h: 10, select }],
        }),
        1,
      ),
    ).toThrow(VisualizationError);
  }
});

it("discards superseded work both in flight and in the queue", async () => {
  const box = framed();
  const controller = new AbortController();
  const hung = wasmModule("loop", hostileLoopWasm("loop"));
  const pending = Array.from({ length: 6 }, () =>
    drawRows(box, hung, { rows: [] }, 100, {
      signal: controller.signal,
      rowCount: 0,
      label: String,
      onSelect: () => {},
    }),
  );
  await new Promise(requestAnimationFrame);
  controller.abort();
  expect(await Promise.all(pending)).toEqual(pending.map(() => null));
  const fresh = rowsModule(400, false, "ok");
  expect(
    (await box.draw("fresh", fresh, { rows: [0, 1, 2, 3] }, context, { rowCount: 4 })).kind,
  ).toBe("visualization");
});
