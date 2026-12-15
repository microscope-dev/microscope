import { createSocket } from "node:dgram";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import * as path from "node:path";

import type { Locator, Page } from "@playwright/test";

import { card, lifeViews, openDrawings, stopAt, viewsDir } from "./drawings";
import { expect, test } from "./support";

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
  const ports = { http: (http.address() as AddressInfo).port, udp: udp.address().port };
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
      const started = Date.now();
      await openDrawings(page);
      await expect(board.getByText("Drawing…")).toBeVisible();
      await page.getByRole("tab", { name: "Breakpoints" }).first().click();
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("life.c:59");
      await page.getByRole("tab", { name: "Drawings" }).first().click();
      await expect(board.getByRole("alert")).toHaveText(
        "The renderer took longer than 2 s, so microscope stopped it.",
      );
      const took = Date.now() - started;
      expect(took).toBeGreaterThan(1_500);
      expect(took).toBeLessThan(5_000);
    } finally {
      await app.stop();
    }
  });
});
