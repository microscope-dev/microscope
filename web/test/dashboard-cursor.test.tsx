import { createSignal } from "solid-js";
import { expect, test, vi } from "vitest";
import { page } from "vitest/browser";

import type { Rows, Tree } from "../src/dashboards/model";
import { prepare, resolveVisualModule } from "../src/dashboards/packages";
import { createTimeCursor, Visualization } from "../src/dashboards/Visualization";
import { clock, setUtc, zoneName } from "../src/time/zone";
import { decodeAnswer, zonesFor } from "../src/visualize/protocol";
import { VisualizationError } from "../src/visualize/visualization";
import { expectAccessible, render } from "./render";
import { context, framed } from "./sandboxes";
import { encodeSimpleAnswer } from "./wasm-fixtures";

import styles from "../src/dashboards/board.module.css";

const epoch = 1764000000100000001n;
const data: Rows = {
  kind: "rows",
  truncated: false,
  columns: [
    { name: "ts", type: "timestamp" },
    { name: "value", type: "float" },
  ],
  rows: [
    [String(epoch + 2n), 42],
    [String(epoch), 15],
  ],
};

test.for([
  "flame",
  "differential",
  "tree",
  "comparison",
  "functions",
  "logs",
  "table",
  "traces",
  "timeline",
  "waterfall",
  "ranked",
  "breakdown",
])("%s scrolls natively and selects the right record across windows", async (mark) => {
  const flame = mark === "flame" || mark === "differential";
  const tree = flame || ["tree", "functions", "comparison"].includes(mark);
  const ranked = mark === "ranked" || mark === "breakdown";
  const view = ranked ? { mark, fields: { label: "label", value: "value" } } : mark;
  const sandbox = framed();
  const draw = vi.spyOn(sandbox, "draw");
  const select = vi.fn();
  const profile: Tree = {
    kind: "tree",
    unit: "samples",
    truncated: false,
    frames: Array.from({ length: 500 }, (_, depth) => ({
      depth: flame ? depth : 0,
      key: String(depth),
      name: `frame ${depth}`,
      parent: flame && depth ? depth - 1 : null,
      self: flame ? (depth === 499 ? 501 : 1) : 1000 - depth,
      inclusive: 1000 - depth,
      baseline: 1000 - depth,
    })),
  };
  const records: Rows = {
    kind: "rows",
    truncated: false,
    columns: [
      { name: "time", type: "timestamp" },
      { name: "duration", type: "duration" },
      { name: "label", type: "string" },
      { name: "severity", type: "string" },
      { name: "message", type: "string" },
      { name: "trace", type: "string" },
      { name: "value", type: "int" },
    ],
    rows: Array.from({ length: 10000 }, (_, i) => [
      String(epoch),
      1000,
      `event ${i}`,
      "info",
      `event ${i}`,
      String(i),
      i,
    ]),
  };
  const root = render(() => (
    <div style={{ width: "400px" }}>
      <Visualization
        sandbox={sandbox}
        data={tree ? profile : records}
        view={view}
        select={select}
      />
    </div>
  ));
  const viewport = root.querySelector<HTMLElement>(`.${styles.viewport}`);
  if (!viewport) throw new Error("no viewport");
  const plot = () => viewport.querySelector<HTMLElement>('[role="listbox"]');
  await expect.poll(plot).toBeTruthy();
  const first = plot();
  if (!first) throw new Error("no graph");
  const top = first.getBoundingClientRect().top;
  const initial = draw.mock.calls.length;
  for (const y of [12, 83, 244, 720]) {
    viewport.scrollTop = y;
    await new Promise(requestAnimationFrame);
    expect(first.getBoundingClientRect().top).toBe(top - y);
  }
  await new Promise(requestAnimationFrame);
  expect(draw).toHaveBeenCalledTimes(initial);
  expect(first.clientHeight).toBeLessThan(viewport.scrollHeight);
  viewport.scrollTop = viewport.scrollHeight;
  await expect.poll(() => first.isConnected).toBe(false);
  const box = viewport.getBoundingClientRect();
  expect(plot()?.getBoundingClientRect().bottom).toBe(box.bottom);
  const point = { clientX: box.left + 10, clientY: box.bottom - 8 };
  plot()?.dispatchEvent(new MouseEvent("mousemove", point));
  const tip = viewport.querySelector('[role="tooltip"]');
  const last = tree ? 499 : ranked ? 0 : 9999;
  expect(tip?.textContent).toContain(tree ? "frame 499," : `event ${last},`);
  expect(tip?.getBoundingClientRect().bottom).toBeLessThanOrEqual(box.bottom);
  plot()?.dispatchEvent(new MouseEvent("click", point));
  expect(select).toHaveBeenCalledWith(last, tip?.textContent);
  if (flame) await expect.poll(() => viewport.scrollTop).toBe(0);
  else expect(viewport.scrollTop).toBe(viewport.scrollHeight - viewport.clientHeight);
});

test("resizing only the viewport height redraws the chart", async () => {
  const [height, resize] = createSignal(320);
  const sandbox = framed();
  const root = render(() => (
    <Visualization
      sandbox={sandbox}
      data={data}
      view="bars"
      viewportHeight={height()}
      select={() => {}}
    />
  ));
  const viewport = root.querySelector<HTMLElement>(`.${styles.viewport}`);
  const plotHeight = () => viewport?.querySelector<HTMLElement>('[role="listbox"]')?.clientHeight;
  await expect.poll(plotHeight).toBe(320);
  expect(viewport?.clientHeight).toBe(320);
  resize(140);
  await expect.poll(plotHeight).toBe(140);
  expect(viewport?.clientHeight).toBe(140);
});

test("keyboard navigation and synchronized readouts follow the visible window", async () => {
  const sandbox = framed();
  const cursor = createTimeCursor();
  const select = vi.fn();
  const spans: Rows = {
    ...data,
    columns: [
      { name: "ts", type: "timestamp" },
      { name: "duration", type: "duration" },
      { name: "label", type: "string" },
    ],
    rows: Array.from({ length: 400 }, (_, i) => [String(epoch), 4, `span ${i}`]),
  };
  const root = render(() => (
    <div style={{ width: "400px" }}>
      <Visualization sandbox={sandbox} data={data} view="bars" cursor={cursor} select={select} />
      <Visualization
        sandbox={sandbox}
        data={spans}
        view="timeline"
        cursor={cursor}
        select={select}
      />
    </div>
  ));
  const charts = () => root.querySelectorAll<HTMLElement>('[role="listbox"]');
  await expect.poll(() => charts().length).toBe(2);
  const [source, target] = charts();
  const viewport = root.querySelectorAll<HTMLElement>(`.${styles.viewport}`)[1];
  if (!source || !target || !viewport) throw new Error("missing chart");
  source.dispatchEvent(
    new PointerEvent("pointermove", { clientX: source.getBoundingClientRect().left + 100 }),
  );
  viewport.scrollTop = 240;
  const readout = target.querySelector(`.${styles.readout}`);
  await expect.poll(() => readout?.textContent).toContain("label: span 10");
  expect(readout?.getBoundingClientRect().top).toBe(viewport.getBoundingClientRect().top);
  target.focus({ preventScroll: true });
  const press = (key: string) => charts()[1]?.dispatchEvent(new KeyboardEvent("keydown", { key }));
  for (let i = 0; i < 110; i++) press("ArrowDown");
  await expect.poll(() => target.isConnected).toBe(false);
  expect(document.activeElement).toBe(charts()[1]);
  press("ArrowDown");
  press("Enter");
  expect(select).toHaveBeenCalledWith(
    111,
    expect.stringContaining("duration: 4 ns, label: span 111"),
  );
});

test("a bundled chart sends exact epoch boundaries through the worker", async () => {
  const { plugin: pkg, input, rowCount, times } = prepare("bars", data, context.width, 0, 216);
  const mod = await resolveVisualModule(pkg);
  const outcome = await framed().draw(
    "bars",
    mod,
    input,
    { ...context, zones: zonesFor(times, true) },
    { rowCount },
  );
  if (outcome.kind !== "visualization") throw new Error(JSON.stringify(outcome));
  expect(outcome.visualization.timeAxis).toEqual({
    fromNs: String(epoch),
    toNs: String(epoch + 4n),
  });
});

test("time axes accept only increasing timestamps on row plots", () => {
  const withTime = (showsTime: [bigint, bigint]) =>
    encodeSimpleAnswer({
      width: 10,
      height: 10,
      marks: [{ kind: "rect", x: 0, y: 0, w: 10, h: 10, showsTime }],
    });
  const ok = decodeAnswer(withTime([-1n, 0n]), 2);
  expect(ok.kind === "drawing" && ok.visualization.timeAxis).toEqual({ fromNs: "-1", toNs: "0" });
  const ignoredWithoutRows = decodeAnswer(withTime([-1n, 0n]));
  expect(ignoredWithoutRows.kind === "drawing" && ignoredWithoutRows.visualization.timeAxis).toBe(
    undefined,
  );
  for (const range of [
    [0n, 0n],
    [10n, 5n],
  ] as [bigint, bigint][]) {
    expect(() => decodeAnswer(withTime(range), 2)).toThrow(VisualizationError);
  }
  const subnormal = decodeAnswer(
    encodeSimpleAnswer({
      width: 200,
      height: 100,
      marks: [{ kind: "rect", x: 10, y: 0, w: 1e-320, h: 100, showsTime: [0n, 1000n] }],
    }),
    2,
  );
  expect(subnormal.kind === "drawing" && subnormal.visualization.timeAxis).toEqual({
    fromNs: "0",
    toNs: "1000",
  });
});

test("hover at the edges keeps the tooltip inside the chart without adding scrollbars", async () => {
  const sandbox = framed();
  const root = render(() => (
    <div style={{ width: "200px" }}>
      <Visualization
        sandbox={sandbox}
        data={data}
        cursor={createTimeCursor()}
        select={() => {}}
        view="line"
      />
    </div>
  ));
  const viewport = root.querySelector<HTMLElement>(`.${styles.viewport}`);
  if (!viewport) throw new Error("no viewport");
  await expect.poll(() => viewport.querySelector('[role="listbox"]')).toBeTruthy();
  const chart = viewport.querySelector('[role="listbox"]');
  const tip = viewport.querySelector('[role="tooltip"]');
  if (!chart || !tip) throw new Error("no chart or tooltip");
  const box = chart.getBoundingClientRect();
  for (const clientX of [box.right - 1, box.left + 1]) {
    for (const clientY of [box.bottom - 1, box.top + 1]) {
      chart.dispatchEvent(new PointerEvent("pointermove", { clientX, clientY }));
      chart.dispatchEvent(new MouseEvent("mousemove", { clientX, clientY }));
      expect(tip).toBeVisible();
      const rect = tip.getBoundingClientRect();
      expect(rect.left).toBeGreaterThanOrEqual(box.left);
      expect(rect.top).toBeGreaterThanOrEqual(box.top);
      expect(rect.right).toBeLessThanOrEqual(box.right);
      expect(rect.bottom).toBeLessThanOrEqual(box.bottom);
      expect(viewport.scrollHeight).toBe(viewport.clientHeight);
      expect(viewport.scrollWidth).toBe(viewport.clientWidth);
    }
  }
  chart.dispatchEvent(new MouseEvent("mouseleave"));
  expect(tip).not.toBeVisible();
});

test("pointer movement synchronizes timestamps, not percentages, without drawing or selecting", async () => {
  setUtc(true);
  const sandbox = framed();
  const cursor = createTimeCursor();
  const select = vi.fn();
  const draw = vi.spyOn(sandbox, "draw");
  const shifted: Rows = {
    ...data,
    rows: [
      [String(epoch + 4n), 42],
      [String(epoch + 2n), 15],
    ],
  };
  const root = render(() => (
    <>
      {[400, 200].map((width) => (
        <div style={{ width: `${width}px` }}>
          <Visualization
            sandbox={sandbox}
            data={width === 400 ? data : shifted}
            cursor={cursor}
            select={select}
            view="bars"
          />
        </div>
      ))}
    </>
  ));
  await expect.poll(() => root.querySelectorAll(`.${styles.cursor}`).length).toBe(2);
  const lines = root.querySelectorAll<HTMLElement>(`.${styles.cursor}`);
  const source = root.querySelector('[role="listbox"]');
  if (!source) throw new Error("no chart");
  const move = (x: number) =>
    source.dispatchEvent(
      new PointerEvent("pointermove", { clientX: source.getBoundingClientRect().left + x }),
    );
  move(100);
  expect(lines[1]).not.toBeVisible();
  move(300);
  expect(lines[0]?.style.left).toBe("75%");
  expect(lines[1]?.style.left).toBe("25%");
  const peer = root.querySelectorAll(`.${styles.readout}`)[1];
  expect(peer).toBeVisible();
  expect(peer).toHaveTextContent("ts: 2025-11-24T16:00:00.100000003Z, value: 15");
  source.dispatchEvent(new PointerEvent("pointerleave"));
  expect(peer).not.toBeVisible();
  expect(lines[0]).not.toBeVisible();
  await new Promise(requestAnimationFrame);
  expect(draw).toHaveBeenCalledTimes(2);
  expect(select).not.toHaveBeenCalled();
});

test("flame visualization expands to requested viewport height and shows click hint", async () => {
  const flameData: Tree = {
    kind: "tree",
    unit: "nanoseconds",
    truncated: false,
    frames: [
      { key: '["main"]', name: "main", parent: null, depth: 0, self: 1e9, inclusive: 2e9 },
      { key: '["main"]["work"]', name: "work", parent: 0, depth: 1, self: 1e9, inclusive: 1e9 },
    ],
  };
  render(() => (
    <div style={{ width: "640px" }}>
      <Visualization
        sandbox={framed()}
        data={flameData}
        view="flame"
        viewportHeight={576}
        hint="Click a frame for details"
        select={() => {}}
      />
    </div>
  ));
  await expect.element(page.getByText("Inclusive: 2 s")).toBeVisible();
  await expect.element(page.getByText("Click a frame for details")).toBeVisible();
  const viewport = document.querySelector<HTMLElement>(`.${styles.viewport}`);
  expect(viewport?.getBoundingClientRect().height).toBe(576);
  await expectAccessible();
});

test.each([true, false])("charts tell the time as the page does, with UTC %s", async (utc) => {
  setUtc(utc);
  for (const at of [Date.UTC(2026, 0, 15, 6, 7), Date.UTC(2026, 6, 15, 6, 7)]) {
    const ns = BigInt(at) * 1_000_000n;
    const {
      plugin: pkg,
      input,
      rowCount,
      times,
    } = prepare(
      "logs",
      {
        kind: "rows",
        truncated: false,
        columns: [
          { name: "ts", type: "timestamp" },
          { name: "severity", type: "string" },
          { name: "body", type: "string" },
        ],
        rows: [[String(ns), "info", "hello"]],
      },
      600,
      0,
      90,
    );
    const mod = await resolveVisualModule(pkg);
    const outcome = await framed().draw(
      "logs",
      mod,
      input,
      { ...context, width: 600, utc, zones: zonesFor(times, utc) },
      { rowCount },
    );
    if (outcome.kind !== "visualization") throw new Error(JSON.stringify(outcome));
    expect(outcome.visualization.caption).toBe(`1 log, ${zoneName(ns)}`);
    expect(outcome.visualization.shapes).toContainEqual(
      expect.objectContaining({ text: clock(ns, 12) }),
    );
  }
});
