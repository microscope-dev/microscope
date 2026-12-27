import { createServer } from "node:http";
import type { AddressInfo } from "node:net";

import {
  hostileImportWasm,
  hostileLoopWasm,
  hostileMemoryWasm,
  hostileOobWasm,
  hostilePanicWasm,
} from "../test/wasm-fixtures";
import { card, lifeViews, openDrawings, stopAt, viewsDir } from "./drawings";
import { expect, test } from "./support";

test.describe("hostile Wasm visualizers", () => {
  test("refuses a Wasm module that imports host functions before running it", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "imports.views": lifeViews({ imports: "        generation = generation" }),
      "imports.wasm": hostileImportWasm("imports"),
    });
    const app = await stopAt(page, "life", views, "life.c:55");
    try {
      await expect(card(page, "life").getByRole("alert")).toContainText(
        "may not import host functions",
      );
    } finally {
      await app.stop();
    }
  });

  test("traps out-of-bounds reads, guest panics, and memory exhaustion without harming the page", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "hostile.views": lifeViews({
        oob: "        generation = generation",
        oom: "        generation = generation",
        boom: "        generation = generation",
      }),
      "oob.wasm": hostileOobWasm("oob"),
      "oom.wasm": hostileMemoryWasm("oom"),
      "boom.wasm": hostilePanicWasm("boom", "bad guest panic"),
    });
    const app = await stopAt(page, "life", views, "life.c:55", { open: false });
    try {
      await page.evaluate(() => {
        document.cookie = "secret=page";
        localStorage.setItem("x", "page");
      });
      await openDrawings(page);
      const board = card(page, "life");
      await expect(board.getByRole("alert")).toBeVisible();
      await board.getByRole("button", { name: "oom", exact: true }).click();
      await expect(board.getByRole("alert")).toBeVisible();
      await board.getByRole("button", { name: "boom", exact: true }).click();
      await expect(board.getByRole("alert")).toContainText("bad guest panic");
      expect(await page.evaluate(() => [document.cookie, localStorage.getItem("x")])).toEqual([
        "secret=page",
        "page",
      ]);
    } finally {
      await app.stop();
    }
  });

  test("frame CSP uses wasm-unsafe-eval and blocks eval and network egress", async ({ page }) => {
    const arrived: string[] = [];
    const http = createServer((request, response) => {
      arrived.push(`${request.method} ${request.url}`);
      response.end("x");
    });
    await new Promise<void>((resolve) => {
      http.listen(0, "127.0.0.1", resolve);
    });
    const port = (http.address() as AddressInfo).port;
    const views = await viewsDir(test.info(), {});
    const app = await stopAt(page, "life", views, "life.c:55", { open: false });
    try {
      const response = await page.request.get(`${app.origin}/visualizer-frame`);
      const policy = response.headers()["content-security-policy"] ?? "";
      expect(policy).toContain("'wasm-unsafe-eval'");
      expect(policy).not.toContain("'unsafe-eval'");
      expect(policy).toContain("default-src 'none'");
      expect(policy).toContain("sandbox allow-scripts");
      await fetch(`http://127.0.0.1:${port}/control`);
      expect(arrived).toEqual(["GET /control"]);
    } finally {
      await app.stop();
      http.close();
    }
  });

  test("a Wasm visualizer that loops forever is stopped at 2 s and the page keeps working", async ({
    page,
  }, info) => {
    const views = await viewsDir(info, {
      "spin.views": lifeViews({ spin: "        generation = generation" }),
      "spin.wasm": hostileLoopWasm("spin"),
    });
    const app = await stopAt(page, "life", views, "life.c:55", { open: false });
    try {
      const board = card(page, "life");
      const started = Date.now();
      await openDrawings(page);
      await expect(board.getByText("Drawing…")).toBeVisible();
      await page.getByRole("tab", { name: "Breakpoints" }).first().click();
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("life.c:55");
      await page.getByRole("tab", { name: "Drawings" }).first().click();
      await expect(board.getByRole("alert")).toHaveText(
        "The renderer took longer than 2 s, so Microscope stopped it.",
      );
      const took = Date.now() - started;
      expect(took).toBeGreaterThan(1_500);
      expect(took).toBeLessThan(5_000);
    } finally {
      await app.stop();
    }
  });
});
