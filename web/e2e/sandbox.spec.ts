import { createSocket } from "node:dgram";
import { readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import * as path from "node:path";

import type { Locator, Page } from "@playwright/test";

import { card, lifeViews, stopAt, viewsDir } from "./drawings";
import { expect, expectAccessible, test } from "./support";

/**
 * Runs hostile.js against the life fixture with an HTTP and a UDP listener it tries to reach.
 * Every probe must find its way out absent or blocked, and nothing may arrive but our controls.
 */
async function probe(
  page: Page,
  mode: "picture" | "live",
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
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      await page.evaluate(() => {
        document.cookie = "secret=page";
        localStorage.setItem("x", "page");
      });
      const found = await outcomes(card(page, "life"));
      expect(found.length).toBeGreaterThan(20);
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
  test("a hostile renderer reaches nothing outside its sandbox", async ({ page }) => {
    await probe(page, "picture", async (drawn) => {
      await expect(drawn.locator("[data-picture=svg]")).toHaveAttribute(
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
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      const board = card(page, "life");
      const started = Date.now();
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

  test("a picture with too many shapes is refused before it reaches the page", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "bomb.views": lifeViews({ bomb: "        generation = generation" }),
      "bomb.js": `microscope.draw(() => microscope.picture({
  width: 10,
  height: 10,
  shapes: Array.from({ length: 2_000_000 }, () => microscope.rect({ x: 0, y: 0, width: 1, height: 1 })),
}));
`,
    });
    const app = await stopAt(page, "life", views, "life.c:59");
    try {
      const board = card(page, "life");
      // The worker refuses it; the page's own check would have to receive it first.
      await expect(board.getByRole("alert")).toHaveText(
        "bomb.js: the picture has more than 100000 shapes",
      );
      await expect(board.locator("[data-picture]")).toHaveCount(0);
      // The page stays responsive and draws again at the next stop.
      await page.getByRole("tab", { name: "Breakpoints" }).first().click();
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("life.c:59");
    } finally {
      await app.stop();
    }
  });
});

test("a renderer edited on disk draws again with no action", async ({ page }, info) => {
  const views = await viewsDir(info, {
    "gen.views": lifeViews({ gen: "        generation = generation" }),
    "gen.js": `microscope.draw(({ generation }) => microscope.picture({
  width: 40, height: 20, shapes: [], caption: \`first \${generation}\`,
}));
`,
  });
  const app = await stopAt(page, "life", views, "life.c:59");
  try {
    const drawn = card(page, "life").locator("[data-picture=svg]");
    await expect(drawn).toHaveAttribute("aria-label", /^first \d+$/u);
    await writeFile(
      path.join(views, "gen.js"),
      `microscope.draw(({ generation }) => microscope.picture({
  width: 40, height: 20, shapes: [], caption: \`second \${generation}\`,
}));
`,
    );
    await expect(drawn).toHaveAttribute("aria-label", /^second \d+$/u);
  } finally {
    await app.stop();
  }
});
