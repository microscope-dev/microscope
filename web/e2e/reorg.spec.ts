import { spawnSync } from "node:child_process";
import * as path from "node:path";

import { expect, type Page, test } from "@playwright/test";

import { fixture, root, startMicroscope } from "./server.ts";
import { skippedServices, skipServices, startServices } from "./services.ts";

const SHOT_DIR = process.env.CAPTURE_SHOTS ?? "";

async function maybeShot(page: Page, name: string): Promise<void> {
  if (!SHOT_DIR) {
    return;
  }
  await page.waitForTimeout(250);
  await page.screenshot({ path: path.join(SHOT_DIR, `${name}.png`) });
}

test.describe("Web UI reorganization acceptance flows", () => {
  test("hosted app: /app/* routes, collapsible rail, Home, Profiler, Machines, and Org Data Policy", async ({
    page,
  }) => {
    test.skip(skipServices, skippedServices);
    const services = await startServices({ agents: true, storage: true });
    try {
      await page.emulateMedia({ colorScheme: "dark" });
      await page.setViewportSize({ width: 1440, height: 900 });
      await page.goto(`${services.origin}/`);
      await page.waitForURL(/\/app$/u, { timeout: 15_000 });

      await page.getByLabel(/username or email/iu).fill("dev");
      await page.getByLabel(/password/iu).fill("microscope");
      await page.getByRole("button", { name: /^sign in$/iu }).click();
      const codeField = page.getByLabel(/^code$/iu);
      await codeField.waitFor({ state: "visible", timeout: 5_000 });
      const mail = await services.mail("dev@microscope.dev");
      await codeField.fill(mail.code ?? "");
      await page.getByRole("button", { name: /^sign in$/iu }).click();

      await expect(page.getByTestId("home-page")).toBeVisible({ timeout: 15_000 });
      await expect(page.getByText(/Welcome back, dev/iu)).toBeVisible();
      await maybeShot(page, "after-01-home");

      const rail = page.getByTestId("app-rail");
      await expect(rail).toHaveAttribute("data-collapsed", "false");
      await page.getByTestId("rail-toggle").click();
      await expect(rail).toHaveAttribute("data-collapsed", "true");
      await page.reload();
      await expect(page.getByTestId("app-rail")).toHaveAttribute("data-collapsed", "true");
      await page.getByTestId("rail-toggle").click();
      await expect(rail).toHaveAttribute("data-collapsed", "false");

      await page.getByTestId("nav-profiler").click();
      await page.waitForURL(/\/app\/profiler$/u);
      await expect(page.getByTestId("profiler-hub")).toBeVisible();
      await maybeShot(page, "after-02-profiler-hub");

      await page.getByRole("link", { name: /Fleet overview/iu }).click();
      await page.waitForURL(/\/app\/profiler\/dashboards\/fleet-overview/u);
      await expect(page.getByTestId("scope-bar")).toBeVisible({ timeout: 15_000 });
      await expect(page.getByRole("menubar", { name: "Menus" })).toBeVisible();
      await page.getByTestId("rail-toggle").click();
      await maybeShot(page, "after-03-fleet-dashboard");
      await page.getByTestId("rail-toggle").click();

      await page.getByTestId("nav-machines").click();
      await page.waitForURL(/\/app\/machines/u);
      await expect(page.getByTestId("machines-page")).toBeVisible();
      await expect(page.getByRole("menubar", { name: "Menus" })).toHaveCount(0);
      await maybeShot(page, "after-04-machines");

      await page.getByTestId("nav-debugger").click();
      await page.waitForURL(/\/app\/debug\/start/u);
      await expect(page.getByTestId("debug-start-page")).toBeVisible();
      await maybeShot(page, "after-05-debug-start");

      await page.getByTestId("nav-account").click();
      await page.waitForURL(/\/app\/account$/u);
      await expect(page.getByTestId("account-shell")).toBeVisible();
      await page.getByRole("link", { name: "Personal Data Policy" }).click();
      await page.waitForURL(/\/app\/account\/data\/services$/u);
      await expect(page.getByTestId("data-policy-panel")).toBeVisible();
      await maybeShot(page, "after-06-account-data");
      await page.getByTestId("data-tab-privacy").click();
      await page.waitForURL(/\/app\/account\/data\/privacy$/u);
    } finally {
      await services.stop();
    }
  });

  test("local microscope web: Debugger session under /app/debug/s/* and clean local rail", async ({
    page,
  }) => {
    const server = await startMicroscope([fixture("kvstore")], "");
    try {
      await page.emulateMedia({ colorScheme: "dark" });
      await page.setViewportSize({ width: 1440, height: 900 });
      await page.goto(server.link);
      await page.waitForURL(/\/app\/debug\/s\//u, { timeout: 15_000 });

      await expect(page.getByTestId("nav-debugger")).toBeVisible();
      await expect(page.getByTestId("nav-profiler")).toBeVisible();
      await expect(page.getByTestId("nav-machines")).toHaveCount(0);
      await expect(page.getByTestId("nav-orgs")).toHaveCount(0);

      await expect(page.getByRole("menubar", { name: "Menus" })).toBeVisible();
      await expect(page.getByRole("toolbar", { name: "Run" })).toBeVisible();

      await page.keyboard.press("F5");
      await page.getByTestId("status").getByText("Running").waitFor({ timeout: 10_000 });
      await page.waitForTimeout(300);
      await page.keyboard.press("F6");
      await page.getByTestId("status").getByText("Stopped").waitFor({ timeout: 10_000 });
      await page.getByTestId("rail-toggle").click();
      await maybeShot(page, "after-07-debugger-session");
    } finally {
      await server.stop();
    }
  });

  test("local microscope web: Capture profiler under /app/profiler/captures/* is full-width with menu bar", async ({
    page,
  }, testInfo) => {
    const file = testInfo.outputPath("spin.usprof");
    spawnSync(
      path.join(root, "target", "debug", "microscope"),
      ["record", "-o", file, "--syscalls", "off", "--duration", "0.3", "--", fixture("spin")],
      { stdio: "ignore" },
    );
    const server = await startMicroscope([file], "");
    try {
      await page.emulateMedia({ colorScheme: "dark" });
      await page.setViewportSize({ width: 1440, height: 900 });
      await page.goto(server.link);
      await page.waitForURL(/\/app\/profiler\/captures\//u, { timeout: 15_000 });

      await expect(page.getByRole("menubar", { name: "Menus" })).toBeVisible();
      await expect(page.getByRole("tab", { name: "Explorer" })).toHaveCount(0);
      await expect(page.getByRole("tab", { name: "Account" })).toHaveCount(0);
      await maybeShot(page, "after-08-capture-profiler");
    } finally {
      await server.stop();
    }
  });
});
