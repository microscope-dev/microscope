import * as path from "node:path";

import type { Page } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { cdpFor, expectFlat, usage, watchErrors, watchWasm } from "./health";
import { orgByApi } from "./orgs";
import { capture, localApp, refreshDashboard, root, skipServices, unique } from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);

/** How many stops the debugger's Stop history keeps. */
const MOST_STOPS = 200;

/** Resolves on the next stopped event the page's debugger socket hears. */
function nextStop(page: Page): () => Promise<void> {
  let waiting: (() => void) | null = null;
  page.on("websocket", (socket) => {
    socket.on("framereceived", ({ payload }) => {
      if (typeof payload === "string" && payload.includes('"event":"stopped"')) {
        waiting?.();
        waiting = null;
      }
    });
  });
  return () =>
    new Promise((done) => {
      waiting = done;
    });
}

test.describe("soak", () => {
  test("100 debug steps keep memory and Workers flat", async ({ page }) => {
    test.setTimeout(45_000);
    const errors = await watchErrors(page);
    await watchWasm(page);
    const stopped = nextStop(page);
    const app = await localApp(["--stop-at-entry", fixture("spin")]);
    try {
      await page.goto(app.control);
      const status = page.locator("main output").first();
      await expect(status).toContainText("Program loaded, not started");
      await page.keyboard.press("F5");
      await expect(status).toContainText("Stopped");
      await page
        .getByRole("toolbar", { name: "Run controls" })
        .getByLabel("By instruction")
        .check();

      const step = async (times: number) => {
        for (let at = 0; at < times; at += 1) {
          const stop = stopped();
          await page.keyboard.press("F11");
          await stop;
        }
        // The panes ask for the stack and values after each stop; let the last ones land.
        await expect(status).toContainText("Stopped");
      };

      // Warm up until the stop history is full: it keeps the last 200 stops by design
      // (MOST_STOPS in debugger/session.ts), so measuring while it fills counts its rows.
      // By then V8 has also compiled the hot code.
      await step(MOST_STOPS + 20);
      // Its pane is a hidden tab, so count the rendered rows rather than what is on screen.
      await expect(page.locator('ol[aria-label="Stop history"] > li')).toHaveCount(MOST_STOPS);
      const cdp = await cdpFor(page);
      const before = await usage(page, cdp);
      await step(100);
      const after = await usage(page, cdp);
      expectFlat("100 debug steps", before, after, 1);
      expect(errors()).toEqual([]);
    } finally {
      await app.stop();
    }
  });

  test("opening and closing the capture dashboard keeps memory and Workers flat", async ({
    page,
  }) => {
    test.setTimeout(30_000);
    const errors = await watchErrors(page);
    await watchWasm(page);
    const app = await localApp([capture("shop-head.usprof")]);
    try {
      await page.goto(app.control);
      const scope = page.getByRole("region", { name: "Inclusive CPU" });
      const cycle = async (times: number) => {
        for (let at = 0; at < times; at += 1) {
          for (const name of ["Data", "Chart"]) {
            await scope.getByRole("button", { name }).click();
            await expect(scope.getByRole("listbox")).toBeVisible();
          }
          await clientNavigate(page, "/app/debug/start");
          await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
          await clientNavigate(page, "/app/dashboards/local");
          await expect(scope.getByRole("listbox")).toBeVisible();
        }
      };
      await expect(scope.getByRole("listbox")).toBeVisible();
      // Warm up longer than the steps: V8 keeps compiling hot code for a few rounds.
      await cycle(4);
      const cdp = await cdpFor(page);
      const before = await usage(page, cdp);
      expect(before.workers).toBeGreaterThan(0);
      expect(before.wasm).toBeGreaterThan(0);
      await cycle(10);
      const after = await usage(page, cdp);
      expectFlat("10 dashboard opens, 20 view changes", before, after, 1);
      expect(errors()).toEqual([]);
    } finally {
      await app.stop();
    }
  });

  test.describe("with services", () => {
    test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

    test("50 live dashboard refreshes keep memory and Workers flat", async ({ page, auth }) => {
      test.setTimeout(30_000);
      await signedIn(page, auth);
      const org = await orgByApi(page, auth, unique("Soak "));
      const errors = await watchErrors(page);
      await watchWasm(page);
      await page.goto(`${auth.origin}/app/dashboards/live?org=${org}`);
      // Only the reads counted here.
      await page.getByRole("button", { name: "Live", exact: true }).click();
      const cycle = async (count: number) => {
        for (let i = 0; i < count; i++) {
          const answer = page
            .context()
            .waitForEvent("response", (r) => r.url().endsWith("/api/query/flame"));
          await refreshDashboard(page);
          expect((await answer).ok()).toBe(true);
          await expect(page.locator('[data-panel][aria-busy="true"]')).toHaveCount(0);
        }
      };
      await expect(page.getByText("No data in this selection.")).toHaveCount(2);
      await cycle(10);
      const cdp = await cdpFor(page);
      const before = await usage(page, cdp);
      await cycle(50);
      expectFlat("50 refreshes", before, await usage(page, cdp), 1);
      expect(errors()).toEqual([]);
    });
  });
});

/** Moves to another page inside the app, as a link click does, keeping the same JS heap. */
async function clientNavigate(page: Page, to: string) {
  await page.evaluate((target) => {
    history.pushState(null, "", target);
    dispatchEvent(new PopStateEvent("popstate"));
  }, to);
}
