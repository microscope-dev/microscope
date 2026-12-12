import axe from "axe-core";
import { afterEach, expect, it, vi } from "vitest";

import { drawRows } from "../src/visualize/draw";
import { Sandbox } from "../src/visualize/sandbox";
import { validate } from "../src/visualize/visualization";
import { context, framed, renderer } from "./sandboxes";

const mounted: HTMLElement[] = [];
afterEach(() => {
  for (const element of mounted.splice(0)) {
    element.remove();
  }
  vi.unstubAllGlobals();
});

const code = renderer(
  "rows",
  `microscope.draw(({rows, dense}, {width, theme}) => {
  if (typeof fetch !== 'undefined' || typeof WebSocket !== 'undefined') throw Error('network access');
  return microscope.visualization({width, height: 40, caption: theme + ' ' + width,
    shapes: Array(dense ? 2001 : 1).fill(microscope.rect({x:0,y:0,width,height:40,select:'rows[0]'})),
    bands: [
      {top:0,end:16,spans:[[0,width,0]]},
      {top:20,end:40,spans:[[0,width/4,1],[width/4,width*0.7,2],[width*0.8,width,3]]}
    ]});
});`,
);

function key(element: HTMLElement, value: string): void {
  element.dispatchEvent(new KeyboardEvent("keydown", { key: value, bubbles: true }));
}

it("loads a worker in the opaque frame served by Vite", async () => {
  const url = "/visualizer-frame";
  const response = await fetch(url);
  expect(response.headers.get("content-security-policy")).toBe(
    "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval'; worker-src blob:; frame-ancestors 'self'; base-uri 'none'; form-action 'none'",
  );
  expect((await response.text()).match(/<\/script>/gu)).toHaveLength(1);
  const sandbox = new Sandbox(url);
  try {
    expect((await sandbox.draw("rows", code, { rows: [0, 1, 2, 3] }, context)).kind).toBe(
      "visualization",
    );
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
      document.documentElement.dataset.theme = theme;
      const frame = await drawRows(box, code, { rows, dense }, width, {
        signal: controller.signal,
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
  const script = renderer(
    "events",
    `microscope.draw(({rows}) => microscope.visualization({width:100,height:60,
    shapes:rows.map((_,i)=>microscope.rect({x:0,y:i*20,width:100,height:20,select:'rows['+i+']'}))}));`,
  );
  const host: { id: number | null } = { id: null };
  for (const rows of [[102, 103], [101, 102, 103], [101]]) {
    const controller = new AbortController();
    const frame = await drawRows(box, script, { rows }, 100, {
      signal: controller.signal,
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

it("rejects malformed bands on both sides, using the pre-draw row count", async () => {
  const box = framed();
  const script = renderer(
    "invalid",
    `microscope.draw(({rows,bands}) => {
    rows.push(2);
    return microscope.visualization({width:10,height:10,shapes:[],bands});
  });`,
  );
  const band = { top: 0, end: 10, spans: [[0, 10, 0]] };
  for (const bands of [
    [band, band],
    [{ ...band, top: NaN }],
    [{ ...band, end: 11 }],
    [{ ...band, spans: [] }],
    [
      {
        ...band,
        spans: [
          [0, 3, 0],
          [2, 4, 0],
        ],
      },
    ],
    [{ ...band, spans: [[0, 11, 0]] }],
    [{ ...band, spans: [[0, Infinity, 0]] }],
    [{ ...band, spans: [[0, 1, 1]] }],
    [{ ...band, spans: [[0, 1, 0.5]] }],
    [{ ...band, spans: Array.from({ length: 100001 }) }],
  ]) {
    expect(() =>
      validate({ type: "visualization", width: 10, height: 10, shapes: [], bands }, 1),
    ).toThrow();
    expect((await box.draw("invalid", script, { rows: [1], bands }, context)).kind).toBe("failed");
  }
  for (const select of ["x", "rows[1]", "rows[00]", "rows[0].x"]) {
    expect(() =>
      validate(
        {
          type: "visualization",
          width: 10,
          height: 10,
          shapes: [{ type: "circle", x: 1, y: 1, r: 1, select }],
        },
        1,
      ),
    ).toThrow("input row");
  }
});

it("discards superseded work both in flight and in the queue", async () => {
  const box = framed();
  const controller = new AbortController();
  const hung = renderer("hang", "microscope.draw(() => new Promise(() => {}));");
  const pending = Array.from({ length: 6 }, () =>
    drawRows(box, hung, { rows: [] }, 100, {
      signal: controller.signal,
      label: String,
      onSelect: () => {},
    }),
  );
  await new Promise(requestAnimationFrame);
  controller.abort();
  expect(await Promise.all(pending)).toEqual(pending.map(() => null));
  expect((await box.draw("fresh", code, { rows: [0, 1, 2, 3] }, context)).kind).toBe(
    "visualization",
  );
});
