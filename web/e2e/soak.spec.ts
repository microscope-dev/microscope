import * as path from "node:path";

import type { Page, Route } from "@playwright/test";

import { expect, signedIn, test } from "./accounts";
import { cdpFor, expectFlat, usage, watchErrors, watchWasm } from "./health";
import { orgByApi } from "./orgs";
import { capture, localApp, root, skipServices, unique } from "./support";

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

  test("opening and closing the capture profiler and its panes keeps memory and Workers flat", async ({
    page,
  }) => {
    test.setTimeout(30_000);
    const errors = await watchErrors(page);
    await watchWasm(page);
    const app = await localApp([capture("shop-head.usprof")]);
    try {
      await page.goto(app.control);
      const scope = page.getByRole("group", { name: "Capture scope" });
      const cycle = async (times: number) => {
        for (let at = 0; at < times; at += 1) {
          for (const layout of ["Syscalls", "Flamegraph focus", "Overview"]) {
            await page
              .getByRole("group", { name: "Workspace menus" })
              .getByRole("button", { name: "View" })
              .click();
            await page.getByRole("menuitem", { name: `Layout: ${layout}` }).click();
            await expect(page.locator("[data-pane]:not([hidden])").first()).toBeVisible();
          }
          // Leave the workspace, which ends its engine Worker, and come back to a new one.
          await clientNavigate(page, "/app/debug/start");
          await expect(page.getByRole("heading", { name: "Start debugging" })).toBeVisible();
          await clientNavigate(page, "/app/profiler/local");
          await expect(scope).toContainText("shop-head.usprof");
          await expect(
            page.getByRole("application", { name: /flamegraph/iu }).first(),
          ).toBeVisible();
        }
      };
      await expect(scope).toContainText("shop-head.usprof");
      // Warm up longer than the steps: V8 keeps compiling hot code for a few rounds.
      await cycle(4);
      const cdp = await cdpFor(page);
      const before = await usage(page, cdp);
      expect(before.workers).toBeGreaterThan(0);
      expect(before.wasm).toBeGreaterThan(0);
      await cycle(10);
      const after = await usage(page, cdp);
      expectFlat("10 profiler opens, 30 layouts", before, after, 1);
      expect(errors()).toEqual([]);
    } finally {
      await app.stop();
    }
  });

  test.describe("with services", () => {
    test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

    test("500 live stream ticks keep memory and Workers flat", async ({ page, auth }) => {
      test.setTimeout(30_000);
      await signedIn(page, auth);
      const org = await orgByApi(page, auth, unique("Soak "));
      const errors = await watchErrors(page);
      await watchWasm(page);

      // Each stream sends a batch of ticks and ends; the next waits until the test lets it go,
      // so both measurements happen in the same quiet state.
      let batch = 0;
      let release: () => void = () => {};
      let gate = Promise.resolve();
      const hold = () => {
        gate = new Promise((done) => {
          release = done;
        });
      };
      await page.context().route("**/api/query/stream", async (route: Route) => {
        const mine = batch;
        batch += 1;
        if (mine === 1 || mine === 6) {
          await gate;
        }
        if (mine > 6) {
          await route.fulfill({ status: 500, json: { error: "done" } });
          return;
        }
        await route.fulfill({
          status: 200,
          contentType: "text/event-stream",
          body: ticks(mine, mine === 0 ? 20 : 100),
        });
      });
      const last = (at: number) =>
        page.getByRole("button", { name: new RegExp(`host-${at}-\\d+-last`, "u") });

      hold();
      await page.goto(`${auth.origin}/app/profiler/live?org=${org}&range=15m&refresh=5s`);
      await expect(last(0)).toBeVisible({ timeout: 10_000 });
      await expect.poll(() => batch).toBe(2);
      const cdp = await cdpFor(page);
      const before = await usage(page, cdp);
      expect(before.workers).toBe(1);

      const first = release;
      hold();
      first();
      await expect(last(5)).toBeVisible({ timeout: 20_000 });
      await expect.poll(() => batch).toBe(7);
      const after = await usage(page, cdp);
      expectFlat("500 stream ticks", before, after, 1);
      release();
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

const NOW_NS = Date.now() * 1e6;

/** One stream's events: `count` ticks, each a fresh answer for every pane. */
function ticks(stream: number, count: number): string {
  const event = (name: string, data: unknown) =>
    `event: ${name}\ndata: ${JSON.stringify(data)}\n\n`;
  const out = [event("status", { serverTimeNs: NOW_NS, watchedMachines: 2, newestDataNs: NOW_NS })];
  const times = Array.from({ length: 15 }, (_, at) => NOW_NS - (15 - at) * 60e9);
  for (let tick = 0; tick < count; tick += 1) {
    const salt = stream * 1000 + tick;
    const common = { serverTimeNs: NOW_NS, newestDataNs: NOW_NS };
    const body = { unit: "cores", locked: false, newestDataNs: NOW_NS, gaps: [] };
    const name = `host-${stream}-${tick}${tick === count - 1 ? "-last" : ""}`;
    out.push(
      event("pane", {
        ...common,
        id: "flame",
        kind: "flame",
        data: {
          ...body,
          nodes: 3,
          own: [0, 1 + (salt % 7), 2],
          total: [3 + (salt % 7), 1 + (salt % 7), 2],
          key: [0, 1, 2],
          depth: [0, 1, 1],
          keys: [
            { name: "main", kind: "native" },
            { name: `work_${salt}`, kind: "native" },
            { name: "idle", kind: "native" },
          ],
          weight: 3 + (salt % 7),
          samples: 100 + salt,
          truncated: false,
          coarse: false,
        },
      }),
      event("pane", {
        ...common,
        id: "machines",
        kind: "by_machine",
        data: {
          ...body,
          timestampsNs: times,
          bucketNs: 60e9,
          median: 1,
          machines: [name, "steady"].map((hostname, at) => ({
            machineId: at + 1,
            hostname,
            environment: "prod",
            overall: 1 + at + (salt % 3),
            distanceFromMedian: at,
            values: times.map((_, bucket) => ((bucket + salt) % 5) + at),
          })),
        },
      }),
      event("pane", {
        ...common,
        id: "breakdown",
        kind: "breakdown",
        data: {
          ...body,
          dimension: "service",
          total: 10,
          baseTotal: null,
          rows: [{ value: `svc-${salt % 4}`, total: 10, share: 1 }],
        },
      }),
    );
  }
  return out.join("");
}
