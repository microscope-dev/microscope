import { readFile, writeFile } from "node:fs/promises";
import * as path from "node:path";

import type { Locator, Page } from "@playwright/test";

import {
  card,
  continueButton,
  drawings,
  fixtureViews,
  lifeViews,
  visualization,
  stopAt,
  toolbar,
  viewsDir,
} from "./drawings";
import { expect, expectAccessible, expectNoHorizontalOverflow, test, VIEWPORTS } from "./support";

const tab = (board: Locator, name: string) =>
  board.getByRole("group", { name: /^Renderers for /u }).getByRole("button", { name, exact: true });

/** How many of each kind of element a drawing holds, so a blank one with the right label fails. */
const counts = (drawn: Locator, kinds: Record<string, number>) =>
  drawn.evaluate(
    (svg, names) =>
      Object.fromEntries(names.map((name) => [name, svg.querySelectorAll(name).length])),
    Object.keys(kinds),
  );

async function expectShapes(drawn: Locator, kinds: Record<string, number>): Promise<void> {
  await expect.poll(() => counts(drawn, kinds)).toEqual(kinds);
}

test.describe("built-in visualizers", () => {
  test("the seven chart renderers draw one C struct", async ({ page }) => {
    const app = await stopAt(page, "metrics", fixtureViews("c/metrics"), "metrics.c:119");
    try {
      const board = card(page, "m");
      const drawn = board.locator("[data-visualization=svg]");
      // The line plot's band has a rect a column, so its count follows the card's width.
      const expected: [string, RegExp, Record<string, number>][] = [
        [
          "line-plot",
          /^n=600 · min 10\.0253 at \[233\] · max 251 at \[361\]/u,
          { polyline: 2, polygon: 2 },
        ],
        ["histogram", /^n=5000 · 29 bins/u, { rect: 29 }],
        ["box-plot", /^4 groups · quartiles/u, { rect: 4, circle: 28 }],
        ["scatter-plot", /^n=700 · x 1 to 150\.822/u, { circle: 700 }],
        ["heatmap", /^8 × 24 cells · diverging around 0/u, { rect: 193 }],
        ["bitmap", /^64 × 40 gray8/u, { canvas: 1 }],
        ["bits", /^1 × 64-bit .* 0x102$/u, { rect: 64 }],
      ];
      for (const [name, caption, kinds] of expected) {
        await tab(board, name).click();
        await expect(tab(board, name)).toHaveAttribute("aria-pressed", "true");
        await expect(drawn).toHaveAttribute("aria-label", caption);
        await expectShapes(drawn, kinds);
        if (name === "line-plot") {
          const points = await drawn.locator("polyline").first().getAttribute("points");
          expect(points?.split(/[\s,]+/u).length).toBeGreaterThan(100);
        }
        if (name === "bitmap") {
          const size = await drawn
            .locator("canvas")
            .evaluate((canvas: HTMLCanvasElement) => [canvas.width, canvas.height]);
          expect(size).toEqual([64, 40]);
        }
      }
      await expect(board).toContainText("built-in");
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });

  test("bar and donut charts draw Go maps and arrays", async ({ page }) => {
    const app = await stopAt(page, "charts", fixtureViews("go/charts"), "main.go:44");
    try {
      await expect(visualization(page, "hits")).toHaveAttribute(
        "aria-label",
        /^56 entries · total 2150 · max 600 at \/api\/search/u,
      );
      await expect(visualization(page, "bytes")).toHaveAttribute(
        "aria-label",
        /^10 slices · total 385000/u,
      );
      await expect(card(page, "bytes")).toContainText("donut-chart");
      await expect(visualization(page, "hours")).toHaveAttribute(
        "aria-label",
        /^24 entries · total \d+/u,
      );
      await expectShapes(visualization(page, "hits"), { rect: 41 });
      await expectShapes(visualization(page, "bytes"), { path: 8 });
      await expectShapes(visualization(page, "hours"), { rect: 24 });
      // A slice names its value on hover, as SVG titles do.
      await expect(
        visualization(page, "bytes").locator("title", { hasText: "text/html" }).first(),
      ).toBeAttached();
    } finally {
      await app.stop();
    }
  });

  test("flame graphs draw from parent links and from folded stacks", async ({ page }) => {
    const app = await stopAt(page, "profile", fixtureViews("rust/profile"), "main.rs:70");
    try {
      for (const name of ["profile", "folded"]) {
        await expect(visualization(page, name)).toHaveAttribute(
          "aria-label",
          "12 frames · 105 in all · width = total",
        );
        await expectShapes(visualization(page, name), { rect: 12 });
      }
      await expect(visualization(page, "profile").getByText("main", { exact: true })).toBeVisible();
    } finally {
      await app.stop();
    }
  });
});

const liveCanvas = (board: Locator) => board.locator("canvas[data-live]");

/** 32 × 20 colors sampled across a live canvas, as #rrggbb. */
function sample(canvas: Locator): Promise<string[]> {
  return canvas.evaluate((source: HTMLCanvasElement) => {
    const copy = document.createElement("canvas");
    copy.width = source.width;
    copy.height = source.height;
    const pen = copy.getContext("2d") as CanvasRenderingContext2D;
    pen.drawImage(source, 0, 0);
    const colors: string[] = [];
    for (let row = 0; row < 20; row++) {
      for (let column = 0; column < 32; column++) {
        const x = Math.floor(((column + 0.5) * source.width) / 32);
        const y = Math.floor(((row + 0.5) * source.height) / 20);
        const [r = 0, g = 0, b = 0] = pen.getImageData(x, y, 1, 1).data;
        colors.push(`#${[r, g, b].map((part) => part.toString(16).padStart(2, "0")).join("")}`);
      }
    }
    return colors;
  });
}

const coverage = (colors: string[]) =>
  colors.filter((color) => color !== colors[0]).length / colors.length;

const difference = (a: string[], b: string[]) =>
  a.filter((color, index) => color !== b[index]).length / a.length;

/** Waits until the renderer has drawn a frame after every event sent so far. */
async function caughtUp(canvas: Locator, events?: number): Promise<void> {
  const sent = events ?? Number(await canvas.getAttribute("data-sent"));
  await expect
    .poll(async () => Number(await canvas.getAttribute("data-seen")))
    .toBeGreaterThanOrEqual(sent);
}

async function centre(canvas: Locator): Promise<[number, number]> {
  const box = await canvas.boundingBox();
  if (box === null) {
    throw new Error("the canvas is not on screen");
  }
  return [box.x + box.width / 2, box.y + box.height / 2];
}

function openMesh(page: Page) {
  return stopAt(page, "mesh", fixtureViews("cpp/mesh"), "mesh.cpp:139");
}

test.describe("live drawings", () => {
  test("the WebGL mesh turns, zooms, and keeps its camera across a step", async ({
    page,
    browserName,
  }) => {
    const app = await openMesh(page);
    try {
      const board = card(page, "torus");
      const canvas = liveCanvas(board);
      const webgl = await page.evaluate(
        () => new OffscreenCanvas(1, 1).getContext("webgl2") !== null,
      );
      if (!webgl) {
        // Headless Firefox has no WebGL; the card says so and offers a restart.
        expect(browserName).toBe("firefox");
        await expect(board.getByRole("alert")).toContainText("WebGL is unavailable");
        await expect(board.getByRole("button", { name: "Restart" })).toBeVisible();
        return;
      }
      await expect(board.getByText("1,920 vertices · 3,840 triangles")).toBeVisible();
      await expect(canvas).toHaveAttribute("data-stop", /\d+/u);
      const stop = Number(await canvas.getAttribute("data-stop"));
      const first = await sample(canvas);
      const surface = first[0] as string;
      expect(first.filter((color) => color !== surface).length / first.length).toBeGreaterThan(0.1);

      const [x, y] = await centre(canvas);
      await page.mouse.move(x - 100, y);
      await page.mouse.down();
      await page.mouse.move(x + 200, y + 60, { steps: 4 });
      // Letting go draws nothing new, so wait for the moves, not the release.
      const moved = Number(await canvas.getAttribute("data-sent"));
      await page.mouse.up();
      await caughtUp(canvas, moved);
      const turned = await sample(canvas);
      expect(difference(turned, first)).toBeGreaterThan(0.1);

      // Keys go to the renderer while the canvas has focus: W shows the wireframe.
      await expect(canvas).toBeFocused();
      await page.keyboard.press("w");
      await caughtUp(canvas);
      const wired = await sample(canvas);
      expect(difference(wired, turned)).toBeGreaterThan(0.05);
      // A blank canvas differs too; the edges must be drawn.
      expect(coverage(wired)).toBeGreaterThan(0.05);
      await page.keyboard.press("w");

      await page.mouse.move(x, y);
      await page.mouse.wheel(0, -200);
      await caughtUp(canvas);
      const zoomed = await sample(canvas);
      expect(coverage(zoomed) - coverage(turned)).toBeGreaterThan(0.05);

      // F5 still reaches the page; the next stop redraws in the same session and camera.
      const drawn = await canvas.elementHandle();
      await page.keyboard.press("F5");
      await expect(canvas).toHaveAttribute("data-stop", String(stop + 1));
      await expect(canvas).toHaveAttribute("data-session", "1");
      expect(await drawn?.evaluate((element) => element.isConnected)).toBe(true);
      // The torus changes shape each tick, so compare how much of the canvas it fills.
      const stepped = await sample(canvas);
      const near = Math.abs(coverage(stepped) - coverage(zoomed));
      expect(near).toBeLessThan(Math.abs(coverage(stepped) - coverage(first)));

      await canvas.focus();
      await page.keyboard.press("Escape");
      await expect(canvas).not.toBeFocused();
    } finally {
      await app.stop();
    }
  });

  test("a live 2-D renderer names a joint and opens it", async ({ page }) => {
    const app = await openMesh(page);
    try {
      const board = card(page, "skeleton");
      const canvas = liveCanvas(board);
      // Cards above may grow as they draw or fail and push this one away, even mid-hover.
      await expect(async () => {
        await board.scrollIntoViewIfNeeded();
        await expect(board.getByText("7 bones · zoom 1.00")).toBeVisible({ timeout: 1_000 });
        await expect(canvas).toHaveAttribute("data-stop", /\d+/u, { timeout: 1_000 });
        const [x, y] = await centre(canvas);
        await page.mouse.move(x, y);
        await expect(board.getByRole("tooltip")).toHaveText("hips: (0, 0)", { timeout: 1_000 });
      }).toPass();
      await page.mouse.down();
      await page.mouse.up();
      await expect(board.getByRole("region", { name: "Part skeleton.bones[0]" })).toBeVisible();
      await page.mouse.wheel(0, 400);
      await expect(board.getByText("7 bones · zoom 0.67")).toBeVisible();
    } finally {
      await app.stop();
    }
  });
});

test.describe("drawing any expression", () => {
  test("a pinned drawing lives in the link, opens for a viewer, and goes when removed", async ({
    page,
    browser,
  }) => {
    const app = await stopAt(page, "metrics", fixtureViews("c/metrics"), "metrics.c:119");
    try {
      const pane = drawings(page);
      await pane.getByRole("textbox", { name: "Expression to draw" }).fill("m.cpu");
      await pane.getByRole("combobox", { name: "Renderer" }).selectOption("line-plot");
      await pane.getByRole("button", { name: "Draw", exact: true }).click();
      const drawParam = () => new URL(page.url()).searchParams.get("draw");
      await expect.poll(drawParam).toBe("m.cpu~line-plot");
      const pinned = card(page, "m.cpu as line-plot");
      // It lands below the value's own card, and comes into view to draw.
      await expect(pinned).toBeInViewport();
      await expect(pinned.locator("[data-visualization=svg]")).toHaveAttribute(
        "aria-label",
        /^n=600 /u,
      );

      // A link someone shares opens the same drawing, also for a viewer.
      const link = new URL(page.url());
      const other = await browser.newContext();
      const viewer = await other.newPage();
      await viewer.goto(app.view);
      await viewer.goto(`${app.origin}${link.pathname}${link.search}`);
      await viewer.getByRole("tab", { name: "Drawings" }).click();
      await card(viewer, "m.cpu as line-plot").scrollIntoViewIfNeeded();
      await expect(
        card(viewer, "m.cpu as line-plot").locator("[data-visualization=svg]"),
      ).toHaveAttribute("aria-label", /^n=600 /u);
      await other.close();

      await page.reload();
      await page.getByRole("tab", { name: "Drawings" }).click();
      await pinned.scrollIntoViewIfNeeded();
      await expect(pinned.locator("[data-visualization=svg]")).toBeVisible();
      await pinned.getByRole("button", { name: "Remove m.cpu" }).click();
      await expect(pinned).toBeHidden();
      await expect.poll(drawParam).toBeNull();
    } finally {
      await app.stop();
    }
  });

  test("a renderer that does not exist or does not fit says why", async ({ page }) => {
    const app = await stopAt(page, "metrics", fixtureViews("c/metrics"), "metrics.c:119");
    try {
      const url = new URL(page.url());
      url.searchParams.set("draw", "m~nowhere,m.tick~mesh");
      await page.goto(url.href);
      await page.getByRole("tab", { name: "Drawings" }).click();
      await expect(card(page, "m as nowhere").getByRole("alert")).toContainText("nowhere");
      // A live renderer given the wrong inputs fails where it reads them. It only runs on screen,
      // and a visualization landing above can push the card off and stop it, so scroll back each try.
      const misfit = card(page, "m.tick as mesh");
      await expect(async () => {
        await misfit.scrollIntoViewIfNeeded();
        await expect(misfit.getByRole("alert")).toContainText(/^mesh\.js:\d+:\d+: /u, {
          timeout: 1_000,
        });
      }).toPass();
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });

  test("the renderer list empties when the program ends, though older answers arrive later", async ({
    page,
  }, info) => {
    // Holds answers to microscope/renderers once asked, to hand them over after the end.
    let mode: "pass" | "hold" | "drop" = "pass";
    const held: (string | Buffer)[] = [];
    const link: { toPage: ((message: string | Buffer) => void) | null } = { toPage: null };
    await page.routeWebSocket(/\/api\/ws/u, (ws) => {
      const server = ws.connectToServer();
      link.toPage = (message) => ws.send(message);
      ws.onMessage((message) => server.send(message));
      server.onMessage((message) => {
        const renderers =
          typeof message === "string" &&
          (JSON.parse(message) as { command?: unknown }).command === "microscope/renderers";
        if (!renderers || mode === "pass") {
          ws.send(message);
        } else if (mode === "hold") {
          held.push(message);
        }
      });
      ws.onClose(() => server.close());
      server.onClose(() => ws.close());
    });
    const views = await viewsDir(info, {});
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      const options = drawings(page).getByRole("combobox", { name: "Renderer" }).locator("option");
      await expect(options.first()).toBeAttached();

      // Views edited on disk ask for the renderers again.
      mode = "hold";
      await writeFile(
        path.join(views, "gen.js"),
        "microscope.draw(() => microscope.visualization({ width: 1, height: 1, shapes: [] }));\n",
      );
      await writeFile(
        path.join(views, "gen.views"),
        lifeViews({ gen: "        generation = generation" }),
      );
      await expect.poll(() => held.length).toBeGreaterThan(0);
      await toolbar(page).getByRole("button", { name: "Stop", exact: true }).click();
      await expect(options).toHaveCount(0);

      mode = "drop";
      for (const message of held) {
        link.toPage?.(message);
      }
      // Messages arrive in order, so once this shows the held answers were read.
      link.toPage?.(
        JSON.stringify({
          type: "event",
          event: "microscope/notice",
          body: { level: "info", message: "answers delivered" },
        }),
      );
      await expect(page.getByText("answers delivered")).toBeVisible();
      await expect(options).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });

  test("a drawing's inputs show as a table that exports as CSV", async ({ page }) => {
    const app = await stopAt(page, "metrics", fixtureViews("c/metrics"), "metrics.c:119");
    try {
      const board = card(page, "m");
      await tab(board, "histogram").click();
      await expect(board.locator("[data-visualization=svg]")).toHaveAttribute(
        "aria-label",
        /^n=5000/u,
      );
      await board.getByRole("button", { name: "Inputs" }).click();
      const grid = board.getByRole("grid", { name: "Inputs of m" });
      await expect(grid).toHaveAttribute("aria-rowcount", "5001");
      // Virtualized: 5,000 rows, a screenful in the DOM.
      expect(await grid.getByRole("row").count()).toBeLessThan(60);
      await expect(grid.getByRole("row").nth(1)).toContainText("values[0]");

      const download = page.waitForEvent("download");
      await board.getByRole("button", { name: "Export CSV" }).click();
      const file = await (await download).path();
      const lines = (await readFile(file, "utf8")).trimEnd().split("\r\n");
      expect(lines).toHaveLength(5001);
      expect(lines[0]).toBe("path,value");
      expect(lines[1]).toMatch(/^values\[0\],\d/u);
      expect(lines[5000]).toMatch(/^values\[4999\],\d/u);
    } finally {
      await app.stop();
    }
  });
});

/** 3,072 cells: past the SVG limit, so the visualization is drawn on a canvas. */
const CELLS = `microscope.draw(({ cells, columns }) => microscope.visualization({
  width: columns * 6,
  height: (cells.length / columns) * 6,
  shapes: [
    ...Array.from(cells, (alive, index) => {
      const column = index % columns;
      const row = Math.floor(index / columns);
      return microscope.rect({
        x: column * 6, y: row * 6, width: 6, height: 6,
        fill: alive ? "#1a2230" : "#f4f6f9", stroke: "#c0c8d4", strokeWidth: 0.5,
        title: \`\${column},\${row}: \${alive ? "alive" : "dead"}\`,
        select: \`cells[\${index}]\`,
      });
    }),
    microscope.group({ x: 300, y: 40, rotate: 30, shapes: [
      microscope.rect({ x: 0, y: 0, width: 50, height: 20, fill: "#e15759", opacity: 0.7, title: "marker" }),
    ] }),
    microscope.circle({ x: 340, y: 240, r: 24, fill: "none", stroke: "#4e79a7", strokeWidth: 3 }),
  ],
}));
`;

test.describe("canvas visualizations", () => {
  // Fixed size and pixel ratio, so the goldens are exact.
  test.use({ viewport: VIEWPORTS.desktop, deviceScaleFactor: 2, colorScheme: "light" });

  test("thousands of shapes draw crisply at 2× and are named and opened by the pointer", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "cells.views": lifeViews({
        cells: "        cells = bytes(&cells[0][0], sizeof(cells))\n        columns = 64",
      }),
      "cells.js": CELLS,
    });
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      const board = card(page, "life");
      const canvas = board.locator("canvas[data-visualization=canvas]");
      await expect(canvas).toBeVisible();
      await expect(board.locator("svg[data-visualization]")).toHaveCount(0);
      expect(await canvas.evaluate((element: HTMLCanvasElement) => element.width)).toBe(384 * 2);
      await expect(canvas).toHaveScreenshot("life-cells.png", { maxDiffPixelRatio: 0.002 });

      const box = await canvas.boundingBox();
      if (box === null) {
        throw new Error("the canvas is not on screen");
      }
      const scale = box.width / 384;
      const cell = (column: number, row: number) =>
        [box.x + (column * 6 + 3) * scale, box.y + (row * 6 + 3) * scale] as const;
      await page.mouse.move(...cell(31, 20));
      await expect(board.getByRole("tooltip")).toHaveText("31,20: alive");
      await page.mouse.move(...cell(5, 40));
      await expect(board.getByRole("tooltip")).toHaveText("5,40: dead");
      // The marker is painted over the cells, so the pointer finds it, not the cell under it.
      await page.mouse.move(box.x + 310 * scale, box.y + 52 * scale);
      await expect(board.getByRole("tooltip")).toHaveText("marker");
      await page.mouse.click(...cell(31, 20));
      const part = board.getByRole("region", { name: "Part life.cells[1311]" });
      await expect(part.locator("output")).toHaveText("1");
      // The part was read at that stop; the next one has a new frame and new cells.
      await continueButton(page).click();
      await expect(part).toBeHidden();
      await expect(canvas).toBeVisible();
    } finally {
      await app.stop();
    }
  });

  test("a built-in heatmap matches its golden", async ({ page }) => {
    const app = await stopAt(page, "metrics", fixtureViews("c/metrics"), "metrics.c:119");
    try {
      const board = card(page, "m");
      await tab(board, "heatmap").click();
      const drawn = board.locator("[data-visualization=svg]");
      await expect(drawn).toHaveAttribute("aria-label", /^8 × 24 cells/u);
      await expect(drawn).toHaveScreenshot("metrics-heatmap.png", { maxDiffPixelRatio: 0.002 });
    } finally {
      await app.stop();
    }
  });
});

for (const [name, size] of Object.entries(VIEWPORTS)) {
  test(`${name} Drawings pane has no sideways scroll`, async ({ page }) => {
    await page.setViewportSize(size);
    const app = await stopAt(page, "metrics", fixtureViews("c/metrics"), "metrics.c:119");
    try {
      await expect(visualization(page, "m")).toBeVisible();
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });
}
