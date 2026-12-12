import { createSocket } from "node:dgram";
import { readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import * as path from "node:path";

import type { Locator, Page } from "@playwright/test";

import { card, continueButton, lifeViews, openDrawings, stopAt, viewsDir } from "./drawings";
import { expect, expectAccessible, test } from "./support";

/** Every probe hostile.js runs, in its order. */
const PROBES = [
  "fetch",
  "xhr",
  "websocket",
  "eventsource",
  "importScripts",
  "worker",
  "font",
  "beacon",
  "indexedDB",
  "caches",
  "broadcast",
  "webrtc",
  "webtransport",
  "postMessage",
  "listen",
  "close",
  "location",
  "document",
  "cookie",
  "parent",
  "top",
  "localStorage",
];

/**
 * Runs hostile.js against the life fixture with an HTTP and a UDP listener it tries to reach.
 * Every probe must find its way out absent or blocked, and nothing may arrive but our controls.
 */
async function probe(
  page: Page,
  mode: "visualization" | "live",
  outcomes: (drawn: Locator) => Promise<string[]>,
): Promise<void> {
  const arrived: string[] = [];
  const http = createServer((request, response) => {
    arrived.push(`http ${request.method} ${request.url}`);
    response.setHeader("Access-Control-Allow-Origin", "*");
    response.end("x");
  });
  await new Promise<void>((resolve) => {
    http.listen(0, "127.0.0.1", resolve);
  });
  const udp = createSocket("udp4");
  udp.on("message", (message) => arrived.push(`udp ${message.toString("hex").slice(0, 16)}`));
  await new Promise<void>((resolve) => {
    udp.bind(0, "127.0.0.1", resolve);
  });
  const ports = {
    http: (http.address() as AddressInfo).port,
    udp: udp.address().port,
  };
  try {
    const source = await readFile(path.join(import.meta.dirname, "visualizers/hostile.js"), "utf8");
    const views = await viewsDir(test.info(), {
      "hostile.views": lifeViews({ hostile: "        generation = generation" }),
      "hostile.js": source
        .replaceAll("HTTP_PORT", String(ports.http))
        .replaceAll("UDP_PORT", String(ports.udp))
        .replaceAll("MODE", mode),
    });
    const app = await stopAt(page, "life", views, "life.c:59", { open: false });
    try {
      // Set before the renderer runs, so anything it did to them would show.
      await page.evaluate(() => {
        document.cookie = "secret=page";
        localStorage.setItem("x", "page");
      });
      await openDrawings(page);
      const found = await outcomes(card(page, "life"));
      expect(found.map((outcome) => outcome.split(":")[0])).toEqual(PROBES);
      for (const outcome of found) {
        expect(outcome).toMatch(/: (absent|blocked)$/u);
      }
      // The page itself is untouched.
      expect(await page.evaluate(() => [document.cookie, localStorage.getItem("x")])).toEqual([
        "secret=page",
        "page",
      ]);
    } finally {
      await app.stop();
    }

    await fetch(`http://127.0.0.1:${ports.http}/control`);
    udp.send("control", ports.udp, "127.0.0.1");
    await expect.poll(() => arrived.length).toBe(2);
    expect(arrived.toSorted()).toEqual([
      "http GET /control",
      `udp ${Buffer.from("control").toString("hex")}`,
    ]);
  } finally {
    http.close();
    udp.close();
  }
}

test.describe("hostile renderers", () => {
  test("SES refuses module imports before a visualizer runs", async ({ page }, info) => {
    const views = await viewsDir(info, {
      "modules.views": lifeViews({ modules: "        generation = generation" }),
      "modules.js": `microscope.draw(() => import("./other.js"));`,
    });
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      await expect(card(page, "life").getByRole("alert")).toContainText("SES_IMPORT_REJECTED");
    } finally {
      await app.stop();
    }
  });

  test("a hostile renderer reaches nothing outside its sandbox", async ({ page }) => {
    await probe(page, "visualization", async (drawn) => {
      await expect(drawn.locator("[data-visualization=svg]")).toHaveAttribute(
        "aria-label",
        "probes done",
      );
      return drawn.locator("svg text").allTextContents();
    });
  });

  test("a hostile live renderer reaches nothing, with WebGL in use", async ({
    page,
    browserName,
  }) => {
    await probe(page, "live", async (drawn) => {
      await drawn.scrollIntoViewIfNeeded();
      const caption = drawn.getByText(/ · probes done$/u);
      await expect(caption).toBeVisible();
      const [kind, ...found] = (await caption.textContent())?.split(" · ") ?? [];
      // Headless Firefox has no WebGL.
      expect(kind).toBe(browserName === "firefox" ? "2d" : "webgl2");
      return found.slice(0, -1);
    });
  });

  test("a renderer that never returns is stopped at 2 s and the page keeps working", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "spin.views": lifeViews({ spin: "        generation = generation" }),
      "spin.js": "microscope.draw(() => { for (;;) {} });\n",
    });
    const app = await stopAt(page, "life", views, "life.c:59", { open: false });
    try {
      const board = card(page, "life");
      // The draw starts once the card shows, so time it from opening the pane.
      const started = Date.now();
      await openDrawings(page);
      await expect(board.getByText("Drawing…")).toBeVisible();
      // While the renderer spins, the page still answers.
      await page.getByRole("tab", { name: "Breakpoints" }).first().click();
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("life.c:59");
      await page.getByRole("tab", { name: "Drawings" }).first().click();
      await expect(board.getByRole("alert")).toHaveText(
        "The renderer took longer than 2 s, so microscope stopped it.",
      );
      const took = Date.now() - started;
      expect(took).toBeGreaterThan(1_500);
      expect(took).toBeLessThan(5_000);
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });

  test("a visualization with too many shapes is refused before it reaches the page", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "bomb.views": lifeViews({ bomb: "        generation = generation" }),
      "bomb.js": `microscope.draw(({ generation }) => microscope.visualization({
  width: 10,
  height: 10,
  shapes: generation === 1
    ? Array.from({ length: 2_000_000 }, () => microscope.rect({ x: 0, y: 0, width: 1, height: 1 }))
    : [],
  caption: \`generation \${generation}\`,
}));
`,
    });
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      const board = card(page, "life");
      // The worker refuses it; the page's own check would have to receive it first.
      await expect(board.getByRole("alert")).toHaveText(
        "bomb.js: the visualization has more than 100000 shapes",
      );
      await expect(board.locator("[data-visualization]")).toHaveCount(0);
      // The page stays responsive and draws again at the next stop.
      await continueButton(page).click();
      await expect(board.locator("[data-visualization=svg]")).toHaveAttribute(
        "aria-label",
        "generation 2",
      );
      await expect(board.getByRole("alert")).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });
});

const tab = (board: Locator, name: string) =>
  board.getByRole("group", { name: /^Renderers for /u }).getByRole("button", { name, exact: true });

test.describe("visualizations the page must not take", () => {
  test("a renderer cannot slip a visualization past the worker's checks", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "tricks.views": lifeViews({
        deep: "        generation = generation",
        getter: "        generation = generation",
      }),
      // Hides 200,000 shapes below the depth a check might stop at.
      "deep.js": `microscope.draw(() => {
  let shapes = new Array(200_000).fill(microscope.circle({ x: 0, y: 0, r: 1 }));
  for (let depth = 0; depth < 40; depth++) {
    shapes = [microscope.group({ shapes })];
  }
  return microscope.visualization({ width: 10, height: 10, shapes });
});
`,
      // Shows the check no shapes and structured clone half a million.
      "getter.js": `microscope.draw(() => {
  const circle = microscope.circle({ x: 0, y: 0, r: 1 });
  let reads = 0;
  return {
    type: "visualization",
    width: 10,
    height: 10,
    caption: "read once",
    get shapes() {
      reads += 1;
      return reads === 1 ? [] : new Array(500_000).fill(circle);
    },
  };
});
`,
    });
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      const board = card(page, "life");
      await tab(board, "deep").click();
      // Refused by the worker, not by the page after it arrived.
      await expect(board.getByRole("alert")).toHaveText(
        /^deep\.js: shape 0 \(group\)( › shape 0 \(group\))+: groups nest more than 32 deep$/u,
      );
      await tab(board, "getter").click();
      const drawn = board.locator("[data-visualization=svg]");
      await expect(drawn).toHaveAttribute("aria-label", "read once");
      await expect(drawn.locator("circle")).toHaveCount(0);
      await expect(board.getByRole("alert")).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });

  test("an image or a live canvas too large to show is refused", async ({ page }, info) => {
    const views = await viewsDir(info, {
      "large.views": lifeViews({
        wide: "        generation = generation",
        huge: "        generation = generation",
      }),
      "wide.js": `microscope.draw(() => microscope.visualization({ width: 10, height: 10, shapes: [
  microscope.image({
    x: 0, y: 0, width: 10, height: 10, columns: 40_000, rows: 1,
    pixels: new Uint8ClampedArray(40_000 * 4),
  }),
] }));
`,
      "huge.js": `microscope.live((canvas) => {
  canvas.width = 5000;
  canvas.getContext("2d").fillRect(0, 0, 1, 1);
  return { frame() {} };
});
`,
    });
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      const board = card(page, "life");
      await tab(board, "wide").click();
      await expect(board.getByRole("alert")).toHaveText(
        "wide.js returned a visualization the page cannot show: shape 0 (image): `columns` must be at most 32768",
      );
      await tab(board, "huge").click();
      await expect(board.getByRole("alert")).toContainText(
        /^huge\.js: the canvas is 5000 × \d+; a live drawing is at most 4096 pixels a side/u,
      );
      await expect(board.getByRole("button", { name: "Restart" })).toBeVisible();
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });

  test("a live renderer that stops answering is stopped at 2 s", async ({ page }, info) => {
    const views = await viewsDir(info, {
      "hang.views": lifeViews({ hang: "        generation = generation" }),
      "hang.js": "microscope.live(() => ({ frame() { for (;;) {} } }));\n",
    });
    const app = await stopAt(page, "life", views, "life.c:59", { open: false });
    try {
      const board = card(page, "life");
      const started = Date.now();
      await openDrawings(page);
      await expect(board.getByRole("alert")).toContainText(
        "The renderer stopped responding for 2 s, so microscope stopped it.",
      );
      const took = Date.now() - started;
      // Pings go out each second and wait 2 s for an answer.
      expect(took).toBeGreaterThan(1_500);
      expect(took).toBeLessThan(8_000);
      await expect(board.getByRole("button", { name: "Restart" })).toBeVisible();
    } finally {
      await app.stop();
    }
  });
});

test("a slow drawing in one tab does not cover what a newer tab shows", async ({ page }, info) => {
  const views = await viewsDir(info, {
    "tabs.views": lifeViews({
      slow: "        generation = generation",
      broken: "        cells = bytes(0, 4)",
    }),
    "slow.js": `microscope.draw(() => {
  return microscope.visualization({ width: 10, height: 10, shapes: [], caption: "slow" });
});
`,
    "broken.js":
      "microscope.draw(() => microscope.visualization({ width: 1, height: 1, shapes: [] }));\n",
  });
  // Hold the first draw at the frame boundary. Guests have no clock or timers.
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  await page.route("**/visualizer-frame", async (route) => {
    await gate;
    await route.continue();
  });
  const app = await stopAt(page, "life", views, "life.c:59");
  try {
    const board = card(page, "life");
    await tab(board, "slow").click();
    await expect(board).toHaveAttribute("aria-busy", "true");
    // The server refuses this one at once, while the slow one still draws.
    await tab(board, "broken").click();
    release();
    const problem = board.getByRole("alert");
    await expect(problem).toHaveText("Cannot draw: `cells`: `bytes` reads at a null pointer");
    await expect(board).toHaveAttribute("aria-busy", "false");
    await expect(problem).toBeVisible();
    await expect(board.locator("[data-visualization]")).toHaveCount(0);

    await tab(board, "slow").click();
    await expect(board.locator("[data-visualization=svg]")).toHaveAttribute("aria-label", "slow");
  } finally {
    release();
    await app.stop();
  }
});

test("a renderer edited on disk draws again with no action", async ({ page }, info) => {
  const views = await viewsDir(info, {
    "gen.views": lifeViews({ gen: "        generation = generation" }),
    "gen.js": `microscope.draw(({ generation }) => microscope.visualization({
  width: 40, height: 20, shapes: [], caption: \`first \${generation}\`,
}));
`,
  });
  const app = await stopAt(page, "life", views, "life.c:59");
  try {
    const drawn = card(page, "life").locator("[data-visualization=svg]");
    await expect(drawn).toHaveAttribute("aria-label", /^first \d+$/u);
    await writeFile(
      path.join(views, "gen.js"),
      `microscope.draw(({ generation }) => microscope.visualization({
  width: 40, height: 20, shapes: [], caption: \`second \${generation}\`,
}));
`,
    );
    await expect(drawn).toHaveAttribute("aria-label", /^second \d+$/u);
  } finally {
    await app.stop();
  }
});
