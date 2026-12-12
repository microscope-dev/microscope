import { readFile } from "node:fs/promises";
import * as path from "node:path";

import type { Page } from "@playwright/test";

import { watchErrors } from "./health";
import {
  capture,
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  localApp,
  root,
  test,
  VIEWPORTS,
} from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);
const HEAD = capture("shop-head.usprof");

const status = (page: Page) => page.locator("main output").first();
const profile = (page: Page) => page.getByRole("region", { name: "Inclusive CPU" });

test.describe("failure modes", () => {
  test("a debugger socket the server drops mid-session reconnects and steps on", async ({
    page,
  }) => {
    const errors = await watchErrors(page);
    let sockets = 0;
    let cut: () => Promise<void> = () => Promise.resolve();
    // Stands between the page and microscope web, so the test can close the socket from the
    // server's side, as a crashed proxy or a server restart would.
    await page.routeWebSocket("**/api/ws", (socket) => {
      sockets += 1;
      const server = socket.connectToServer();
      cut = () => server.close();
    });
    const app = await localApp(["--stop-at-entry", fixture("spin")]);
    try {
      await page.goto(app.control);
      await expect(status(page)).toContainText("Program loaded, not started");
      await page.keyboard.press("F5");
      await expect(status(page)).toContainText("Stopped");
      const stack = page.getByRole("list", { name: "Call stack" });
      await expect(stack).toContainText("_start");

      await cut();
      // The page showed Stopped before the cut too, so wait for the new socket first.
      await expect.poll(() => sockets).toBe(2);
      await expect(status(page)).toContainText("Stopped");
      await expect(stack).toContainText("_start");
      // The session is the same one: it steps on from where it stopped.
      await page
        .getByRole("toolbar", { name: "Run controls" })
        .getByLabel("By instruction")
        .check();
      await page.getByRole("tab", { name: "Stops", exact: true }).click();
      const stops = page.getByRole("list", { name: "Stop history" }).getByRole("listitem");
      const before = await stops.count();
      await page.keyboard.press("F11");
      await expect(stops).toHaveCount(before + 1);
      expect(errors()).toEqual([]);
    } finally {
      await app.stop();
    }
  });

  test("a debugger that stops for good says so and stops trying", async ({ page, local }) => {
    const errors = await watchErrors(page);
    // Backoff waits are the page's timers; a fake clock skips them.
    await page.clock.install();
    // Browsers slow down sockets to a dead port in real time, which no fake clock skips. Once
    // the server is gone these fail at once instead, as the dead port would.
    let gone = false;
    await page.routeWebSocket("**/api/ws", (socket) => {
      if (gone) {
        socket.close();
      } else {
        socket.connectToServer();
      }
    });
    await page.goto(local.control);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(status(page)).toContainText("No program loaded");
    gone = true;
    await local.stop();
    await expect(page.getByText(/Connection lost\. Reconnecting/u)).toBeVisible();
    const gaveUp = page.getByText("microscope web stopped. Start it again, then reload this page.");
    await expect
      .poll(
        async () => {
          await page.clock.fastForward(5_000);
          return gaveUp.count();
        },
        { intervals: [50] },
      )
      .toBe(1);
    await expect(gaveUp).toHaveRole("alert");
    await expectAccessible(page);
    expect(errors()).toEqual([]);
  });

  test("captures damaged in different ways each say what is wrong", async ({ page, local }) => {
    const errors = await watchErrors(page);
    await page.goto(local.control);
    await page.goto(`${local.origin}/app/dashboards/local`);
    const whole = await readFile(HEAD);

    const versioned = Buffer.from(whole);
    versioned.writeUInt32LE(99, 8);
    const flipped = Buffer.from(whole);
    for (let at = 100; at < 400; at += 1) {
      flipped[at] = (flipped[at] ?? 0) ^ 0xff;
    }
    const garbage = Buffer.concat([whole.subarray(0, 64), Buffer.alloc(4000, 0xa5)]);
    const cases: [string, Uint8Array, RegExp][] = [
      ["empty.usprof", new Uint8Array(), /the file is not a microscope capture/u],
      ["header.usprof", whole.subarray(0, 40), /the file is not a microscope capture/u],
      ["version.usprof", versioned, /version is 99, and this microscope reads version 2/u],
      ["flipped.usprof", flipped, /the capture is damaged: checksum mismatch/u],
      ["garbage.usprof", garbage, /the capture holds no complete chunk/u],
    ];
    for (const [name, bytes, why] of cases) {
      await page
        .getByLabel("Open captures")
        .setInputFiles({ name, mimeType: "application/octet-stream", buffer: Buffer.from(bytes) });
      const alert = profile(page).getByRole("alert");
      await expect(alert).toContainText(why);
    }
    await expectAccessible(page);

    await page.getByLabel("Open captures").setInputFiles(HEAD);
    await expect(profile(page).getByRole("listbox")).toBeVisible();
    await expect(page.getByRole("alert")).toHaveCount(0);
    expect(errors()).toEqual([]);
  });

  test("a slow network shows the capture opening, then the dashboard, at any width", async ({
    page,
  }) => {
    const errors = await watchErrors(page);
    const app = await localApp([HEAD]);
    try {
      let release: () => void = () => {};
      const held = new Promise<void>((done) => {
        release = done;
      });
      await page.route("**/api/captures/0", async (route) => {
        await held;
        await route.continue();
      });
      for (const viewport of [VIEWPORTS.phone, VIEWPORTS.desktop]) {
        await page.setViewportSize(viewport);
        await page.goto(app.control);
        await expect(profile(page).getByText("Reading…")).toBeVisible();
        await expectNoHorizontalOverflow(page);
      }
      await expectAccessible(page);
      release();
      await expect(profile(page).getByRole("listbox")).toBeVisible();
      await expectNoHorizontalOverflow(page);
      expect(errors()).toEqual([]);
    } finally {
      await app.stop();
    }
  });

  test("a page whose code fails to load says so, and loads on retry", async ({ page, local }) => {
    const errors = await watchErrors(page);
    await page.goto(local.control);
    // As when the server goes away while the page fetches its code.
    await page.route("**/assets/panes-*.css", (route) => route.abort());
    await page.goto(`${local.origin}/app/debug/s/local`);
    const failed = page.getByRole("alert");
    await expect(failed).toContainText("This page did not load");
    await expectAccessible(page);
    // Another page clears it.
    await page.getByRole("link", { name: "Dashboards" }).first().click();
    await expect(failed).toHaveCount(0);
    await expect(page).toHaveURL(/\/app\/dashboards/u);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(failed).toContainText("This page did not load");

    await page.unroute("**/assets/panes-*.css");
    await failed.getByRole("button", { name: "Try again" }).click();
    await expect(status(page)).toContainText("No program loaded");
    expect(errors()).toEqual([]);
  });
});
