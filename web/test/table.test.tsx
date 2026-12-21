import { createSignal, flush } from "solid-js";
import { describe, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { nextFrame } from "../src/charts/canvas";
import { drawHeatmap, type HeatGrid, hitHeatmap } from "../src/charts/heatmap";
import { Heatmap } from "../src/charts/HeatmapChart";
import { chartColors } from "../src/charts/theme";
import { buildLane, type Lane, type Span } from "../src/charts/timeline/data";
import {
  AXIS,
  drawTimeline,
  fitLabel,
  gutterFor,
  hitTimeline,
} from "../src/charts/timeline/render";
import { Timeline } from "../src/charts/timeline/Timeline";
import type { View } from "../src/charts/timeseries";
import { setPrefs } from "../src/prefs";
import type { Column, SortKey } from "../src/table/rows";
import { Table } from "../src/table/Table";
import { expectBudget, measure, PERF } from "./perf";
import { expectAccessible, render, settleTransitions } from "./render";

interface Fn {
  name: string;
  self: number;
  total: number;
  module: string;
}

function functions(count: number): Fn[] {
  return Array.from({ length: count }, (_, at) => ({
    name: `fn_${String(at).padStart(6, "0")}`,
    self: (at * 7919) % 1000,
    total: 1000 + ((at * 104_729) % 5000),
    module: ["core", "net", "db", "json"][at % 4] ?? "core",
  }));
}

const COLUMNS: Column<Fn>[] = [
  { id: "name", label: "Function", value: (row) => row.name, width: "minmax(160px, 2fr)" },
  { id: "module", label: "Module", value: (row) => row.module, width: "90px" },
  { id: "self", label: "Self", value: (row) => row.self, align: "end", width: "80px" },
  { id: "total", label: "Total", value: (row) => row.total, align: "end", width: "80px" },
];

function mountTable(rows: Fn[], width = 700, height = 400) {
  const [sort, setSort] = createSignal<SortKey[]>([]);
  const opened: Fn[] = [];
  render(() => (
    <div style={{ width: `${width}px`, height: `${height}px` }}>
      <Table
        label="Top functions"
        rows={rows}
        columns={COLUMNS}
        sort={sort()}
        onSort={setSort}
        onActivate={(row) => opened.push(row)}
      />
    </div>
  ));
  return { sort, opened };
}

const grid = () => page.getByRole("grid", { name: "Top functions" });
const domRows = () => document.querySelectorAll("[role='grid'] [role='row'][aria-selected]");
const firstName = () => domRows()[0]?.querySelector("[role='gridcell']")?.textContent;

const START = Date.UTC(2026, 11, 2, 14, 0, 0);

function lanes(spans: number): Lane[] {
  const out: Lane[] = [];
  const perLane = Math.ceil(spans / 8);
  for (let lane = 0; lane < 8; lane += 1) {
    const list: Span[] = [];
    let t = START;
    for (let at = 0; at < perLane; at += 1) {
      const width = 20 + ((at * 7919 + lane * 31) % 400);
      list.push({ start: t, end: t + width, name: `zone ${at % 12}`, kind: 1 + ((at + lane) % 8) });
      if (at % 5 === 0) {
        list.push({ start: t + 2, end: t + width / 2, name: "inner", kind: 3, depth: 1 });
      }
      t += width + ((at * 13) % 50);
    }
    out.push(buildLane(`t${lane}`, `worker-${lane}`, list));
  }
  return out;
}

function heat(rows = 24, cols = 120): HeatGrid {
  const values = new Float64Array(rows * cols);
  for (let row = 0; row < rows; row += 1) {
    for (let col = 0; col < cols; col += 1) {
      // A latency band that drifts up, plus a hot outlier row.
      const center = 6 + col / 20;
      values[row * cols + col] =
        row === 20 && col > 80 ? 900 : Math.max(0, 200 - 40 * Math.abs(row - center));
    }
  }
  return {
    rows,
    cols,
    values,
    rowLabels: Array.from({ length: rows }, (_, at) => `${Math.trunc(2 ** (at / 2))}ms`),
    x0: START,
    step: 30_000,
  };
}

async function drawn(): Promise<void> {
  flush();
  await expect
    .poll(() => [...document.querySelectorAll("canvas")].every((each) => each.dataset.drawn))
    .toBe(true);
  await nextFrame();
}

describe("virtualized table", () => {
  test("100k rows keep only the visible rows in the DOM and expose grid semantics", async () => {
    await page.viewport(1000, 700);
    mountTable(functions(100_000));
    flush();
    expect(domRows().length).toBeGreaterThan(10);
    expect(domRows().length).toBeLessThan(60);
    expect(grid().element().getAttribute("aria-rowcount")).toBe("100001");
    await expectAccessible();
  });

  test("scrolling 100k rows stays well inside a 60fps frame", PERF, async () => {
    await page.viewport(1000, 700);
    mountTable(functions(100_000));
    flush();
    const element = grid().element() as HTMLElement;
    const costs = await measure(30, (step) => {
      element.scrollTop = (step + 1) * 37_123;
      element.dispatchEvent(new Event("scroll"));
      flush();
      // Forces layout, so the time includes the browser placing the new rows.
      void element.getBoundingClientRect();
      void domRows()[0]?.getBoundingClientRect();
    });
    expectBudget("100k-row table scroll frame", costs, "p95", 8);
    // The rows on screen are the ones the scroll offset says.
    const top = Number(domRows()[0]?.getAttribute("aria-rowindex")) - 2;
    const rowH = Number(getComputedStyle(element).getPropertyValue("--row-h").replace("px", ""));
    expect(Math.abs(top - Math.floor(element.scrollTop / rowH))).toBeLessThanOrEqual(8);
  });

  test("header click sorts, Shift+click adds a key, and aria-sort follows", async () => {
    await page.viewport(1000, 700);
    const { sort } = mountTable(functions(1000));
    await userEvent.click(page.getByRole("button", { name: "Self" }));
    flush();
    expect(sort()).toEqual([{ column: "self", dir: "asc" }]);
    expect(
      page.getByRole("columnheader", { name: "Self" }).element().getAttribute("aria-sort"),
    ).toBe("ascending");
    await userEvent.click(page.getByRole("button", { name: "Self" }));
    flush();
    expect(sort()).toEqual([{ column: "self", dir: "desc" }]);
    // fn_000126 has self 994... the largest self is 999.
    const selfCell = domRows()[0]?.querySelectorAll("[role='gridcell']")[2]?.textContent;
    expect(Number(selfCell)).toBe(999);
    await userEvent.keyboard("{Shift>}");
    await userEvent.click(page.getByRole("button", { name: "Module" }));
    await userEvent.keyboard("{/Shift}");
    flush();
    expect(sort()).toEqual([
      { column: "self", dir: "desc" },
      { column: "module", dir: "asc" },
    ]);
  });

  test("keyboard moves the active row, selects a range, copies CSV, and opens with Enter", async () => {
    await page.viewport(1000, 700);
    const { opened } = mountTable(functions(1000));
    let copied = "";
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText: (text: string) => ((copied = text), Promise.resolve()) },
    });
    (grid().element() as HTMLElement).focus();
    flush();
    await userEvent.keyboard("{ArrowDown}{ArrowDown}{Shift>}{ArrowDown}{ArrowDown}{/Shift}");
    flush();
    expect(document.querySelectorAll("[role='row'][aria-selected='true']")).toHaveLength(3);
    const active = grid().element().getAttribute("aria-activedescendant") ?? "";
    expect(document.querySelector(`#${CSS.escape(active)}`)?.textContent).toBe("fn_000004");
    await userEvent.keyboard("{Control>}c{/Control}");
    flush();
    await expect
      .poll(() => copied)
      .toBe(
        "Function,Module,Self,Total\r\nfn_000002,db,838,5458\r\nfn_000003,json,757,5187\r\nfn_000004,core,676,4916\r\n",
      );
    await userEvent.keyboard("{End}");
    flush();
    // End scrolled the last row into view.
    expect([...domRows()].at(-1)?.textContent).toContain("fn_000999");
    await userEvent.keyboard("{Enter}");
    expect(opened.map((row) => row.name)).toEqual(["fn_000999"]);
    expect(firstName()).not.toBe("fn_000000");
  });

  test("sort headers work from the keyboard, and Enter on a header sorts instead of opening a row", async () => {
    await page.viewport(1000, 700);
    const { sort, opened } = mountTable(functions(50));
    (grid().element() as HTMLElement).focus();
    flush();
    await userEvent.keyboard("{ArrowDown}");
    (page.getByRole("button", { name: "Total" }).element() as HTMLElement).focus();
    await userEvent.keyboard("{Enter}");
    flush();
    expect(sort()).toEqual([{ column: "total", dir: "asc" }]);
    expect(opened).toEqual([]);
    // Headers are in the tab order.
    (page.getByRole("button", { name: "Function" }).element() as HTMLElement).focus();
    await userEvent.keyboard("{Tab}");
    expect(document.activeElement?.textContent).toContain("Module");
  });

  test("row positions follow a density switch, and the cursor survives the list shrinking", async () => {
    await page.viewport(1440, 900);
    const [rows, setRows] = createSignal(functions(500));
    render(() => (
      <div style={{ width: "700px", height: "400px" }}>
        <Table label="Top functions" rows={rows()} columns={COLUMNS} />
      </div>
    ));
    flush();
    const gap = () => {
      const [first, second] = [...domRows()];
      return (second?.getBoundingClientRect().top ?? 0) - (first?.getBoundingClientRect().top ?? 0);
    };
    expect(gap()).toBe(24);
    setPrefs({ density: "comfortable" });
    await expect.poll(() => (flush(), gap())).toBe(30);
    expect(domRows()[0]?.getBoundingClientRect().height).toBe(30);

    (grid().element() as HTMLElement).focus();
    await userEvent.keyboard("{End}");
    flush();
    setRows(functions(10));
    flush();
    const active = grid().element().getAttribute("aria-activedescendant") ?? "";
    expect(document.querySelector(`#${CSS.escape(active)}`)?.textContent).toBe("fn_000009");
    setRows([]);
    flush();
    expect(grid().element().getAttribute("aria-activedescendant")).toBeNull();
  });

  test("rows built inline are built once per update, not once per visible row", async () => {
    // The function panes pass rows={functionRows(...)}; building that per row froze the page.
    await page.viewport(1440, 900);
    const [size, setSize] = createSignal(2000);
    let builds = 0;
    const build = () => {
      builds += 1;
      return functions(size());
    };
    render(() => (
      <div style={{ width: "700px", height: "400px" }}>
        <Table label="Top functions" rows={build()} columns={COLUMNS} />
      </div>
    ));
    flush();
    expect(domRows().length).toBeGreaterThan(10);
    expect(builds).toBe(1);

    setSize(1500);
    flush();
    expect(builds).toBe(2);
    expect(grid().element().getAttribute("aria-rowcount")).toBe("1501");
  });

  for (const [name, width, height] of [
    ["tablet", 820, 1180],
    ["phone", 390, 844],
  ] as const) {
    test(`${name}: no sideways page scroll, 44px rows, and axe passes in both themes`, async () => {
      await page.viewport(width, height);
      render(() => (
        <div
          style={{ width: "100%", height: "600px", display: "flex", "flex-direction": "column" }}
        >
          <div style={{ height: "200px", position: "relative" }}>
            <Timeline label="Threads" lanes={lanes(400)} />
          </div>
          <div style={{ height: "160px", position: "relative" }}>
            <Heatmap label="Latency" grid={heat()} />
          </div>
          <div style={{ flex: "1", "min-height": "0" }}>
            <Table label="Top functions" rows={functions(500)} columns={COLUMNS} />
          </div>
        </div>
      ));
      await drawn();
      expect(document.documentElement.scrollWidth).toBeLessThanOrEqual(width);
      expect(domRows()[0]?.getBoundingClientRect().height).toBe(44);
      for (const theme of ["light", "dark"] as const) {
        setPrefs({ mode: theme });
        settleTransitions();
        await expectAccessible();
      }
    });
  }
});

describe("timeline lanes", () => {
  test(
    "10k spans draw within a 60fps frame while panning, and hit tests find spans",
    PERF,
    async () => {
      const data = lanes(10_000);
      expect(data.reduce((sum, lane) => sum + lane.start.length, 0)).toBeGreaterThan(10_000);
      const canvas = document.createElement("canvas");
      canvas.width = 2400;
      canvas.height = 600;
      const ctx = canvas.getContext("2d");
      if (!ctx) {
        throw new Error("no 2d context");
      }
      const end = Math.max(...data.map((lane) => lane.end.at(-1) ?? 0));
      const colors = chartColors();
      const costs = await measure(30, (frame) => {
        const width = (end - START) * (frame % 2 === 0 ? 1 : 0.1);
        const x0 = START + ((end - START - width) * frame) / 29;
        drawTimeline(ctx, {
          width: 2400,
          height: 600,
          dpr: 2,
          lanes: data,
          view: { x0, x1: x0 + width },
          rowHeight: 18,
          scroll: 0,
          colors,
        });
        ctx.getImageData(0, 0, 1, 1);
      });
      expectBudget("10k-span timeline pan frame", costs, "p95", 16);

      // The first span of lane 0 starts at START; zoomed in on it, its middle hits it.
      const lane = data[0] as Lane;
      const view: View = { x0: START, x1: START + 2000 };
      const first = lane.rows[0]?.[0] ?? -1;
      const middle = ((lane.start[first] ?? 0) + (lane.end[first] ?? 0)) / 2;
      const x = 120 + ((middle - view.x0) / (view.x1 - view.x0)) * (1200 - 120);
      expect(hitTimeline(data, view, 1200, 18, 0, x, 20 + 9)).toEqual({ lane: 0, span: first });
      expect(hitTimeline(data, view, 1200, 18, 0, 60, 29)).toBeNull();
    },
  );

  test("dragging brushes a selection for linked views, and Escape clears it", async () => {
    await page.viewport(1000, 700);
    const [selection, setSelection] = createSignal<View | null>(null);
    render(() => (
      <div style={{ width: "800px", height: "300px", position: "relative" }}>
        <Timeline
          label="Threads"
          lanes={lanes(400)}
          selection={selection()}
          onSelect={setSelection}
        />
      </div>
    ));
    await drawn();
    const target = page.getByRole("application", { name: "Threads" });
    await userEvent.dragAndDrop(target, target, {
      sourcePosition: { x: 200, y: 60 },
      targetPosition: { x: 400, y: 60 },
    });
    flush();
    const chosen = selection();
    expect(chosen).not.toBeNull();
    expect((chosen?.x1 ?? 0) - (chosen?.x0 ?? 0)).toBeGreaterThan(0);
    (target.element() as HTMLElement).focus();
    await userEvent.keyboard("{Escape}");
    flush();
    expect(selection()).toBeNull();
    await expectAccessible();
  });
});

describe("heatmap", () => {
  test("cells are hard-edged blocks in ramp colors, and picking an outlier reports its cell", async () => {
    await page.viewport(1000, 700);
    const picked: { row: number; col: number }[] = [];
    const data = heat();
    render(() => (
      <div style={{ width: "696px", height: "260px", position: "relative" }}>
        <Heatmap label="Latency" grid={data} onPick={(cell) => picked.push(cell)} />
      </div>
    ));
    await drawn();
    const element = page
      .getByRole("application", { name: "Latency" })
      .element() as HTMLCanvasElement;
    // 600px of plot for 120 columns: 5px each; 240px for 24 rows: 10px each.
    await userEvent.click(page.getByRole("application", { name: "Latency" }), {
      position: { x: 96 + 100 * 5 + 2, y: 20 * 10 + 5 },
    });
    expect(picked).toEqual([{ row: 20, col: 100 }]);
    element.focus();
    // The keyboard carries on from the clicked cell: 101 columns of 30s is 14:50:30.
    await userEvent.keyboard("{ArrowRight}{ArrowDown}{Enter}");
    flush();
    expect(picked.at(-1)).toEqual({ row: 21, col: 101 });
    expect(document.querySelector("[aria-live='polite']")?.textContent).toMatch(
      /^1448ms at 14:50:30: /u,
    );

    // The hottest cell draws the ramp's last color, solid across its whole block.
    const canvas = document.createElement("canvas");
    canvas.width = 696;
    canvas.height = 260;
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    if (!ctx) {
      throw new Error("no 2d context");
    }
    const colors = chartColors();
    drawHeatmap(ctx, { width: 696, height: 260, dpr: 1, grid: data, colors, log: false });
    const hot = (colors.heat.at(-1)?.match(/\d+/gu) ?? []).map(Number);
    const block = ctx.getImageData(96 + 100 * 5, 200, 5, 10).data;
    for (let at = 0; at < block.length; at += 4) {
      expect([block[at], block[at + 1], block[at + 2]]).toEqual(hot.slice(0, 3));
    }
  });

  test("an empty grid draws without errors and has no cells to hit", () => {
    const empty: HeatGrid = {
      rows: 0,
      cols: 0,
      values: new Float64Array(),
      rowLabels: [],
      x0: START,
      step: 0,
    };
    const canvas = document.createElement("canvas");
    const ctx = canvas.getContext("2d");
    if (!ctx) {
      throw new Error("no 2d context");
    }
    drawHeatmap(ctx, {
      width: 300,
      height: 100,
      dpr: 1,
      grid: empty,
      colors: chartColors(),
      log: false,
    });
    expect(hitHeatmap(empty, 300, 100, 200, 50)).toBeNull();
  });

  test("on a phone the label gutter narrows, cuts long labels short, and names them on hover", async () => {
    await page.viewport(390, 844);
    const at = (ms: number) => START + ms;
    const long = "tokio-runtime-worker-12 (4243)";
    const fixed = [
      buildLane("main", "main (4242)", [{ start: at(0), end: at(400), name: "serve", kind: 1 }]),
      buildLane("w1", long, [{ start: at(0), end: at(300), name: "compress", kind: 3 }]),
    ];
    render(() => (
      <div style={{ width: "358px", height: "160px", position: "relative" }}>
        <Timeline label="Threads" lanes={fixed} />
      </div>
    ));
    await drawn();
    const timeline = page.getByRole("application", { name: "Threads" });
    expect(gutterFor(358)).toBeLessThanOrEqual(80);
    // The spans start right after the narrow gutter.
    await userEvent.hover(timeline, { position: { x: gutterFor(358) + 4, y: AXIS + 9 } });
    await expect.element(page.getByText("serve", { exact: true })).toBeInTheDocument();

    const ctx = document.createElement("canvas").getContext("2d");
    if (!ctx) {
      throw new Error("no 2d context");
    }
    ctx.font = "11px 'IBM Plex Sans'";
    const room = gutterFor(358) - 10;
    const cut = fitLabel(ctx, long, room);
    expect(cut.endsWith("…")).toBe(true);
    expect(ctx.measureText(cut).width).toBeLessThanOrEqual(room);
    expect(fitLabel(ctx, "main", room)).toBe("main");

    // The whole label is a hover away, and in what a screen reader reads.
    await userEvent.hover(timeline, { position: { x: 10, y: AXIS + 18 + 1 + 9 } });
    await expect.element(page.getByText(long, { exact: true })).toBeInTheDocument();
    const help = (timeline.element() as HTMLElement).getAttribute("aria-describedby") ?? "";
    expect(document.querySelector(`#${CSS.escape(help)}`)?.textContent).toContain(long);
  });

  // Golden PNGs are pinned to Linux FreeType/fontconfig rendering.
  const goldenTest = test.skipIf(!/Linux/u.test(navigator.userAgent));

  goldenTest("matches the timeline lanes golden in light and dark", async () => {
    await page.viewport(900, 500);
    const at = (ms: number) => START + ms;
    const fixed = [
      buildLane("main", "main (4242)", [
        { start: at(0), end: at(400), name: "serve", kind: 1 },
        { start: at(20), end: at(180), name: "parse_json", kind: 2, depth: 1 },
        { start: at(200), end: at(380), name: "render", kind: 4, depth: 1 },
        { start: at(520), end: at(900), name: "serve", kind: 1 },
      ]),
      buildLane("off", "main off-CPU", [
        { start: at(400), end: at(520), name: "futex", kind: 6 },
        { start: at(900), end: at(1000), name: "epoll_wait", kind: 7 },
      ]),
      buildLane("w1", "worker-1 (4243)", [
        { start: at(50), end: at(300), name: "compress", kind: 3 },
        // Three spans under a pixel apart merge into one block.
        { start: at(310), end: at(310.5), name: "tiny", kind: 5 },
        { start: at(310.6), end: at(311), name: "tiny", kind: 5 },
        { start: at(311.2), end: at(311.6), name: "tiny", kind: 5 },
        { start: at(600), end: at(980), name: "write", kind: 8 },
      ]),
    ];
    for (const theme of ["light", "dark"] as const) {
      setPrefs({ mode: theme });
      await document.fonts.load("11px 'IBM Plex Sans'");
      render(() => (
        <div style={{ width: "640px", height: "180px", position: "relative" }}>
          <Timeline label={`Threads ${theme}`} lanes={fixed} />
        </div>
      ));
      settleTransitions();
      await drawn();
      await expect
        .element(page.getByRole("application", { name: `Threads ${theme}` }))
        .toMatchScreenshot(`timeline-${theme}`);
    }
  });

  goldenTest("matches the latency golden in light and dark", async () => {
    await page.viewport(900, 500);
    for (const theme of ["light", "dark"] as const) {
      setPrefs({ mode: theme });
      await document.fonts.load("11px 'IBM Plex Sans'");
      render(() => (
        <div style={{ width: "640px", height: "220px", position: "relative" }}>
          <Heatmap label={`Latency ${theme}`} grid={heat()} log />
        </div>
      ));
      settleTransitions();
      await drawn();
      await expect
        .element(page.getByRole("application", { name: `Latency ${theme}` }))
        .toMatchScreenshot(`heatmap-${theme}`);
    }
  });
});
