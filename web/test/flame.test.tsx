import * as fc from "fast-check";
import { createSignal, flush } from "solid-js";
import { describe, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { nextFrame } from "../src/charts/canvas";
import { type FlameData, frameAt, fromStacks, pathOf, type Stack } from "../src/charts/flame/data";
import { FlameGraph } from "../src/charts/flame/FlameGraph";
import { drawFlame, hitTest } from "../src/charts/flame/render";
import { chartColors } from "../src/charts/theme";
import { functionsOf } from "../src/fleet/tree";
import { setPrefs } from "../src/prefs";
import { type CallTree, formatWeight } from "../src/profiler/model";
import { expectBudget, measure, PERF } from "./perf";
import { expectAccessible, render, settleTransitions } from "./render";

/** A small deterministic profile, the same on every run. */
function profile(diff = false): FlameData {
  const stacks: Stack[] = [
    { frames: ["main", "serve", "parse_json", "alloc"], weight: 210, base: 140 },
    { frames: ["main", "serve", "parse_json", "utf8_validate"], weight: 270, base: 260 },
    { frames: ["main", "serve", "handle", "lock_wait"], weight: 180, base: 60 },
    { frames: ["main", "serve", "handle", "sql_query"], weight: 150, base: 230 },
    { frames: ["main", "serve", "hash"], weight: 60, base: 120 },
    { frames: ["main", "gc", "mark"], weight: 90, base: 90 },
    { frames: ["main", "gc", "sweep"], weight: 40, base: 100 },
  ];
  return fromStacks(diff ? stacks : stacks.map(({ frames, weight }) => ({ frames, weight })));
}

/** About 50k frames: a wide, deep, uneven tree like a real fleet profile. */
function large(): FlameData {
  const stacks: Stack[] = [];
  // xorshift32 stays in 32-bit integers, so it is exact and the same on every run.
  let seed = 2_463_534_242;
  const random = () => {
    seed ^= seed << 13;
    seed ^= seed >>> 17;
    seed ^= seed << 5;
    return (seed >>> 0) / 4_294_967_296;
  };
  while (stacks.length < 8000) {
    const depth = 3 + Math.floor(random() * 14);
    const frames = Array.from(
      { length: depth },
      (_, at) => `fn_${at}_${Math.floor(random() * (at < 2 ? 4 : 300))}`,
    );
    stacks.push({ frames, weight: 1 + Math.floor(random() * 50) });
  }
  return fromStacks(stacks);
}

const graph = (name = "CPU flamegraph") => page.getByRole("application", { name });

async function drawn(): Promise<void> {
  flush();
  await expect.poll(() => document.querySelector("canvas")?.dataset.drawn).toBeTruthy();
  await nextFrame();
}

function mount(data: FlameData, width = 800, orientation?: "flame" | "icicle") {
  const [focus, setFocus] = createSignal<string | null>(null);
  const [query, setQuery] = createSignal("");
  render(() => (
    <div style={{ width: `${width}px`, height: "260px" }}>
      <FlameGraph
        data={data}
        label="CPU flamegraph"
        focus={focus()}
        onFocus={setFocus}
        query={query()}
        onQuery={setQuery}
        {...(orientation ? { orientation } : {})}
      />
    </div>
  ));
  return { focus, setFocus };
}

/** Clicks the middle of a frame's box, using the same hit test the component uses. */
async function clickFrame(data: FlameData, frame: number, focus: number) {
  const element = graph().element() as HTMLCanvasElement;
  const box = element.getBoundingClientRect();
  const x0 = data.start[focus] ?? 0;
  const scale = box.width / (data.total[focus] ?? 1);
  const x = ((data.start[frame] ?? 0) - x0 + (data.total[frame] ?? 0) / 2) * scale;
  const y = (data.depth[frame] ?? 0) * 18 + 9;
  await userEvent.click(graph(), { position: { x, y } });
  flush();
}

describe("flamegraph", () => {
  test("a short flame sits on its root at the bottom, and a click there finds each frame", () => {
    const stacks = fc.array(
      fc.record({
        frames: fc.array(fc.constantFrom("a", "b", "c", "d"), { minLength: 1, maxLength: 6 }),
        weight: fc.integer({ min: 1, max: 50 }),
      }),
      { minLength: 1, maxLength: 8 },
    );
    const canvas = document.createElement("canvas");
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    if (!ctx) {
      throw new Error("no 2d context");
    }
    fc.assert(
      fc.property(stacks, fc.integer({ min: 0, max: 300 }), (list, extra) => {
        const data = fromStacks(list);
        const rowHeight = 18;
        canvas.width = 400;
        canvas.height = data.levels.length * rowHeight + extra;
        const layout = drawFlame(ctx, {
          width: canvas.width,
          height: canvas.height,
          dpr: 1,
          data,
          focus: 0,
          orientation: "flame",
          rowHeight,
          scroll: 0,
          colors: chartColors(),
          hits: null,
          hover: -1,
          selected: -1,
        });
        const scale = canvas.width / (data.total[0] ?? 1);
        for (let frame = 0; frame < data.count; frame += 1) {
          const width = (data.total[frame] ?? 0) * scale;
          if (width < 4) {
            continue;
          }
          // Depth 0 is the bottom row of the canvas, whatever the space above.
          const x = ((data.start[frame] ?? 0) + (data.total[frame] ?? 0) / 2) * scale;
          const y = canvas.height - ((data.depth[frame] ?? 0) + 0.5) * rowHeight;
          expect(hitTest(data, layout, x, y)).toBe(frame);
          const [r, g, b] = ctx.getImageData(Math.floor(x), Math.floor(y), 1, 1).data;
          const [sr, sg, sb] = ctx.getImageData(0, 0, 1, 1).data;
          if (extra >= rowHeight) {
            expect([r, g, b], "a frame is drawn where its click lands").not.toEqual([sr, sg, sb]);
          }
        }
        if (extra >= 1) {
          expect(hitTest(data, layout, canvas.width / 2, 0)).toBe(-1);
        }
      }),
      { numRuns: 60 },
    );
  });

  test("clicking a frame just above the root of a short upright flame zooms to it", async () => {
    await page.viewport(1000, 700);
    const data = profile();
    const { focus } = mount(data, 640, "flame");
    await drawn();
    const box = (graph().element() as HTMLCanvasElement).getBoundingClientRect();
    const main = frameAt(data, "main");
    expect(box.height).toBeGreaterThan(data.levels.length * 18);
    await userEvent.click(graph(), { position: { x: box.width / 2, y: box.height - 18 * 1.5 } });
    flush();
    expect(focus()).toBe(pathOf(data, main));
  });

  test("click zooms to a frame, the breadcrumb zooms back out, and the focus is a stack path", async () => {
    await page.viewport(1000, 700);
    const data = profile();
    const { focus } = mount(data);
    await drawn();
    const parse = frameAt(data, "main;serve;parse_json");
    await clickFrame(data, parse, 0);
    expect(focus()).toBe("main;serve;parse_json");
    await drawn();
    expect((graph().element() as HTMLElement).dataset.focus).toBe(String(parse));

    const crumbs = page.getByRole("navigation", { name: "Zoom path" }).getByRole("button");
    expect(crumbs.elements().map((each) => each.textContent)).toEqual([
      "all",
      "main",
      "serve",
      "parse_json",
    ]);
    await userEvent.click(page.getByRole("button", { name: "serve" }));
    flush();
    expect(focus()).toBe("main;serve");
    await userEvent.click(page.getByRole("button", { name: "all" }));
    flush();
    expect(focus()).toBeNull();
    await expectAccessible();
  });

  test("a focus path from a URL restores the exact frame, and an unknown one shows the root", async () => {
    await page.viewport(1000, 700);
    const data = profile();
    const { setFocus } = mount(data);
    setFocus("main;serve;handle;lock_wait");
    await drawn();
    expect((graph().element() as HTMLElement).dataset.focus).toBe(
      String(frameAt(data, "main;serve;handle;lock_wait")),
    );
    setFocus("main;nope");
    await drawn();
    expect((graph().element() as HTMLElement).dataset.focus).toBe("0");
  });

  test("search highlights matches and reports their share of samples", async () => {
    await page.viewport(1000, 700);
    mount(profile());
    await drawn();
    await userEvent.fill(page.getByRole("searchbox", { name: "Search frames" }), "PARSE");
    flush();
    // parse_json holds 480 of 1000 samples.
    expect(document.querySelector("output")?.textContent).toBe("48% of samples match");
  });

  test("hover shows totals, self, and diff change", async () => {
    await page.viewport(1000, 700);
    const data = profile(true);
    mount(data);
    await drawn();
    const lock = frameAt(data, "main;serve;handle;lock_wait");
    const box = (graph().element() as HTMLElement).getBoundingClientRect();
    const x =
      ((data.start[lock] ?? 0) + (data.total[lock] ?? 0) / 2) * (box.width / (data.total[0] ?? 1));
    await userEvent.hover(graph(), { position: { x, y: 4 * 18 + 9 } });
    flush();
    const tip = document.querySelector("[data-diff]");
    // lock_wait: 180/1000 now vs 60/1000 before is +200%, the strongest regression bucket.
    expect((tip as HTMLElement | null)?.dataset.diff).toBe("3");
    expect(tip?.textContent).toContain("lock_wait");
    expect(tip?.textContent).toContain("total 180 (18%)");
    expect(tip?.textContent).toContain("+200% vs base");
  });

  test("keyboard walks the tree, Enter zooms, Escape zooms out", async () => {
    await page.viewport(1000, 700);
    const data = profile();
    const { focus } = mount(data);
    await drawn();
    (graph().element() as HTMLElement).focus();
    flush();
    const selected = () => Number((graph().element() as HTMLElement).dataset.selected);
    // Down goes to the widest child: main, serve, then parse_json (480 of serve's 870).
    await userEvent.keyboard("{ArrowDown}{ArrowDown}{ArrowDown}");
    flush();
    expect(pathOf(data, selected())).toBe("main;serve;parse_json");
    expect(document.querySelector("[aria-live='polite']:not(output)")?.textContent).toBe(
      "parse_json, total 480 (48%), self 0 (0%)",
    );
    // Siblings sort by name: handle, hash, parse_json.
    await userEvent.keyboard("{ArrowLeft}{ArrowLeft}");
    flush();
    expect(pathOf(data, selected())).toBe("main;serve;handle");
    await userEvent.keyboard("{Enter}");
    flush();
    expect(focus()).toBe("main;serve;handle");
    await userEvent.keyboard("{ArrowRight}");
    flush();
    // Outside the zoomed frame there is nothing to move to, so the selection stays.
    expect(pathOf(data, selected())).toBe("main;serve;handle");
    await userEvent.keyboard("{Escape}");
    flush();
    expect(focus()).toBeNull();
  });

  test("a selected frame on another branch is not outlined over the zoomed frame's ancestors", () => {
    const data = profile();
    const draw = (selected: number) => {
      const canvas = document.createElement("canvas");
      canvas.width = 600;
      canvas.height = 120;
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      if (!ctx) {
        throw new Error("no 2d context");
      }
      drawFlame(ctx, {
        width: 600,
        height: 120,
        dpr: 1,
        data,
        focus: frameAt(data, "main;serve;parse_json"),
        orientation: "icicle",
        rowHeight: 18,
        scroll: 0,
        colors: chartColors(),
        hits: null,
        hover: -1,
        selected,
      });
      return [...ctx.getImageData(0, 0, 600, 120).data];
    };
    // gc sits at depth 2 like serve, but on another branch: nothing of it is on screen.
    expect(draw(frameAt(data, "main;gc"))).toEqual(draw(-1));
    expect(draw(frameAt(data, "main;serve"))).not.toEqual(draw(-1));
  });

  test("50k frames render in under 10ms and hit-test in under 0.2ms", PERF, async () => {
    const data = large();
    expect(data.count).toBeGreaterThan(50_000);
    const canvas = document.createElement("canvas");
    canvas.width = 2400;
    canvas.height = 900;
    const ctx = canvas.getContext("2d");
    if (!ctx) {
      throw new Error("no 2d context");
    }
    const colors = chartColors();
    const frame = {
      width: canvas.width,
      height: canvas.height,
      dpr: 2,
      data,
      focus: 0,
      orientation: "icicle" as const,
      rowHeight: 18,
      scroll: 0,
      colors,
      hits: null,
      hover: -1,
      selected: -1,
    };
    let layout = drawFlame(ctx, frame);
    const drawing = await measure(15, () => {
      layout = drawFlame(ctx, frame);
      ctx.getImageData(0, 0, 1, 1);
    });
    expectBudget("50k-frame flamegraph render", drawing, "median", 10);

    // One hit test is far below the timer's 0.1ms resolution, so time batches of them.
    const batch = 10_000;
    let found = 0;
    const batches = await measure(10, (run) => {
      for (let at = run * batch; at < (run + 1) * batch; at += 1) {
        found += hitTest(data, layout, (at * 7.31) % 1200, (at * 3.17) % 300) >= 0 ? 1 : 0;
      }
    });
    expect(found).toBeGreaterThan(0);
    const each = {
      ...batches,
      median: batches.median / batch,
      p95: batches.p95 / batch,
      wallMedian: batches.wallMedian / batch,
    };
    expectBudget("50k-frame flamegraph hit test", each, "median", 0.2);
  });

  // Golden PNGs are pinned to Linux FreeType/fontconfig rendering.
  const goldenTest = test.skipIf(!/Linux/u.test(navigator.userAgent));

  for (const [mode, diff] of [
    ["standard", false],
    ["diff", true],
  ] as const) {
    for (const theme of ["light", "dark"] as const) {
      goldenTest(`matches the ${mode} ${theme} golden`, async () => {
        await page.viewport(900, 500);
        setPrefs({ mode: theme });
        await document.fonts.load("11px 'JetBrains Mono'");
        mount(profile(diff), 640);
        settleTransitions();
        await drawn();
        await expect.element(graph()).toMatchScreenshot(`flame-${mode}-${theme}`);
      });
    }
  }

  // The goldens above draw icicles, root at the top; this one stands the graph on its root.
  for (const theme of ["light", "dark"] as const) {
    goldenTest(`matches the root-at-the-bottom ${theme} golden`, async () => {
      await page.viewport(900, 500);
      setPrefs({ mode: theme });
      await document.fonts.load("11px 'JetBrains Mono'");
      mount(profile(), 640, "flame");
      settleTransitions();
      await drawn();
      await expect.element(graph()).toMatchScreenshot(`flame-upright-${theme}`);
    });
  }

  test("Top Functions of a 200k-node tree about 80 deep takes under 8ms", PERF, async () => {
    // Live fleet trees reach 450k nodes about 60 deep, and each refresh redoes this.
    const count = 200_000;
    let seed = 2_463_534_242;
    const random = () => {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      return (seed >>> 0) / 4_294_967_296;
    };
    const depth = new Uint32Array(count);
    const key = new Uint32Array(count);
    for (let node = 1; node < count; node += 1) {
      const up = depth[node - 1] ?? 0;
      // Mostly one deeper, sometimes back up a few, so paths stay 40 to 120 deep.
      depth[node] =
        up >= 120
          ? 40 + Math.floor(random() * 40)
          : random() < 0.9
            ? up + 1
            : Math.max(1, up - Math.floor(random() * 10));
      // A few hot functions recur along a path, like an interpreter's eval loop.
      key[node] = random() < 0.3 ? Math.floor(random() * 8) : Math.floor(random() * 20_000);
    }
    const tree: CallTree = {
      count,
      own: new Float64Array(count).fill(1),
      total: new Float64Array(count).fill(1),
      key,
      depth,
      keys: Array.from({ length: 20_000 }, (_, at) => ({
        name: `fn_${at}`,
        kind: "function",
        module: null,
        file: null,
        line: null,
      })),
      weight: count,
      baseOwn: null,
      baseTotal: null,
      baseWeight: null,
    };
    const mean = depth.reduce((sum, each) => sum + each, 0) / count;
    expect(mean).toBeGreaterThan(40);

    let rows = 0;
    const costs = await measure(5, () => {
      rows = functionsOf(tree).rows.length;
    });
    expect(rows).toBeGreaterThan(19_000);
    expectBudget("Top Functions of a 200k-node tree", costs, "median", 8);
  });

  test("tooltip formats total and self with formatValue when provided", async () => {
    const data = fromStacks(
      [
        { frames: ["main", "work"], weight: 17_700_000_000 },
        { frames: ["main", "other"], weight: 8_400_000_000 },
      ],
      "all",
    );
    render(() => (
      <div style={{ width: "600px", height: "240px" }}>
        <FlameGraph
          data={data}
          label="CPU flamegraph"
          formatValue={(v) => formatWeight(v, "nanoseconds")}
        />
      </div>
    ));
    await drawn();
    const element = graph().element() as HTMLCanvasElement;
    const box = element.getBoundingClientRect();
    const work = frameAt(data, "main;work");
    const scale = box.width / (data.total[0] ?? 1);
    const x = ((data.start[work] ?? 0) + (data.total[work] ?? 0) / 2) * scale;
    const y = (data.depth[work] ?? 0) * 18 + 9;
    await userEvent.hover(graph(), { position: { x, y } });
    flush();
    await expect.element(page.getByText("total 17.7 s (67.8%)")).toBeVisible();
    await expect.element(page.getByText("self 17.7 s (67.8%)")).toBeVisible();
  });
});
