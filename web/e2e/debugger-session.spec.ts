import { type ChildProcess, spawn } from "node:child_process";
import * as path from "node:path";
import { createInterface } from "node:readline";

import type { Page } from "@playwright/test";

import { enableInstructionStepping, expect, localApp, root, test } from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);

const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
const button = (page: Page, name: string) =>
  toolbar(page).getByRole("button", { name, exact: true });
const status = (page: Page) => page.locator("main output").first();
const stack = (page: Page) => page.getByRole("list", { name: "Call stack" });
const stops = (page: Page) =>
  page.getByRole("list", { name: "Stop history" }).getByRole("listitem");
const tab = (page: Page, name: string) => page.getByRole("tab", { name, exact: true }).click();
const toasts = (page: Page) => page.locator("[aria-live='polite'] li");

/** Starts a fixture that prints READY once it waits to be attached to. */
async function attachTarget(name: string): Promise<ChildProcess> {
  const target = spawn(fixture(name), [], { stdio: ["pipe", "pipe", "ignore"] });
  await new Promise<void>((ready, failed) => {
    createInterface({ input: target.stdout }).on("line", (line) => {
      if (line === "READY") {
        ready();
      }
    });
    target.on("error", failed);
    target.on("exit", (code) => failed(new Error(`${name} exited with ${code} before READY`)));
  });
  return target;
}

const alive = (pid: number) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

/** Opens the Debug menu and returns one of its items. */
async function debugItem(page: Page, name: string) {
  await page.getByRole("button", { name: "Debug", exact: true }).click();
  return page.getByRole("menuitem", { name: new RegExp(`^${name}`, "u") });
}

test.describe("debugger session", () => {
  test("the Debug menu and command palette share the instruction stepping toggle", async ({
    page,
    local,
  }) => {
    await page.goto(local.control);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(status(page)).toContainText("No program loaded");
    await expect(toolbar(page).getByRole("checkbox")).toHaveCount(0);

    await enableInstructionStepping(page);
    const debug = page.getByRole("button", { name: "Debug", exact: true });
    const option = page.getByRole("menuitemcheckbox", { name: "Step by instruction" });
    await debug.click();
    await expect(option).toBeChecked();
    await page.keyboard.press("Escape");

    await page.keyboard.press("Control+k");
    await page.getByRole("combobox", { name: "Search commands" }).fill("step by instruction");
    await expect(page.getByRole("option", { name: /Step by instruction/u })).toContainText("(on)");
    await page.keyboard.press("Enter");
    await debug.click();
    await expect(option).not.toBeChecked();
  });

  test("a page open before a launch sees the program load", async ({ page }) => {
    const app = await localApp();
    try {
      await page.goto(app.control);
      await page.goto(`${app.origin}/app/debug/s/local`);
      await expect(status(page)).toContainText("No program loaded");

      const other = await page.context().newPage();
      await other.goto(app.control);
      await other.getByRole("textbox", { name: "Program", exact: true }).fill(fixture("basic"));
      await other.getByRole("button", { name: "Launch", exact: true }).click();
      await expect(status(other)).toContainText("Program loaded, not started");

      // The first page heard it too, and can start the program.
      await expect(status(page)).toContainText("Program loaded, not started");
      await button(page, "Start").click();
      await expect(status(page)).toContainText("Program ended");
    } finally {
      await app.stop();
    }
  });

  test("Stop lets go of a process it attached to and leaves it running", async ({
    page,
    local,
  }) => {
    const target = await attachTarget("attach");
    try {
      const pid = target.pid ?? 0;
      await page.goto(local.control);
      await page.getByRole("tab", { name: "Attach to a process" }).click();
      await page.getByLabel("Search processes").fill(String(pid));
      await page.getByRole("list", { name: "Processes" }).getByRole("button").click();
      await expect(status(page)).toContainText("Stopped");

      await button(page, "Stop").click();
      await expect(status(page)).toContainText("No program loaded");
      expect(alive(pid)).toBe(true);
      // Detached, it runs on: given its byte, it finishes the way it would have.
      const exited = new Promise<number | null>((done) => {
        target.on("exit", done);
      });
      target.stdin?.end("x");
      expect(await exited).toBe(23);
    } finally {
      target.kill("SIGKILL");
    }
  });

  test("the run keys start, step, pause, restart, and stop", async ({ page }) => {
    const app = await localApp(["--stop-at-entry", fixture("spin")]);
    try {
      await page.goto(app.control);
      await expect(status(page)).toContainText("Program loaded, not started");
      await page.keyboard.press("F5");
      await expect(status(page)).toContainText("Stopped");
      await tab(page, "Stops");
      await expect(stops(page)).toHaveCount(1);

      await enableInstructionStepping(page);
      // Ctrl+F5 is not a debugger key: it must not run the program on.
      await page.keyboard.press("Control+F5");
      await page.keyboard.press("F11");
      await expect(stops(page)).toHaveCount(2);
      await expect(stops(page).first()).toContainText("Step");
      await page.keyboard.press("F10");
      await expect(stops(page)).toHaveCount(3);
      await expect(stops(page).first()).toContainText("Step");

      // Spinning forever: F6 pauses it wherever it is.
      await page.keyboard.press("F5");
      await expect(status(page)).toContainText("Running");
      await page.keyboard.press("F6");
      await expect(status(page)).toContainText("Stopped");
      await expect(stops(page).first()).toContainText("Paused");

      // Ctrl+Shift+F5 runs it again from the start, which stops at entry once more.
      await page.keyboard.press("Control+Shift+F5");
      await expect(stops(page).first()).toContainText("Entry");
      await page.keyboard.press("Shift+F5");
      await expect(status(page)).toContainText("No program loaded");
    } finally {
      await app.stop();
    }
  });

  test("a viewer's Debug menu and keys are off, and do nothing", async ({ page, browser }) => {
    const app = await localApp(["--stop-at-entry", fixture("basic")]);
    try {
      await page.goto(app.control);
      await button(page, "Start").click();
      await expect(stack(page)).toContainText("_start");

      const other = await browser.newContext();
      const viewer = await other.newPage();
      await viewer.goto(app.view);
      await expect(stack(viewer)).toContainText("_start");
      await tab(viewer, "Stops");
      await expect(stops(viewer)).toHaveCount(1);

      const step = await debugItem(viewer, "Step over");
      await expect(step).toHaveAttribute("aria-disabled", "true");
      await expect(
        viewer.getByRole("menuitemcheckbox", { name: "Step by instruction" }),
      ).toBeDisabled();
      // Clicked anyway, it does nothing.
      await step.dispatchEvent("click");
      await viewer.keyboard.press("Escape");
      await viewer.keyboard.press("F10");
      await viewer.keyboard.press("Shift+F5");

      // The palette lists the same items, off as well.
      await viewer.keyboard.press("Control+k");
      await viewer.getByRole("combobox", { name: "Search commands" }).fill("Continue");
      await expect(viewer.getByRole("option", { name: /Continue/u })).toHaveAttribute(
        "aria-disabled",
        "true",
      );
      await viewer.keyboard.press("Enter");
      await viewer.keyboard.press("Escape");

      // The controller still sees one stop and one program: nothing was sent, and nothing refused.
      // _start has no lines to step by, so the controller steps one instruction.
      await enableInstructionStepping(page);
      await page.keyboard.press("F10");
      await tab(page, "Stops");
      await expect(stops(page)).toHaveCount(2);
      await expect(stops(viewer)).toHaveCount(2);
      await expect(toasts(viewer)).toHaveCount(0);
      await other.close();
    } finally {
      await app.stop();
    }
  });

  test("a core dump's menu offers only Stop, and its keys step nothing", async ({
    page,
    local,
  }) => {
    await page.goto(local.control);
    await page.getByRole("tab", { name: "Open a core dump" }).click();
    await page.getByRole("textbox", { name: "Core dump" }).fill(fixture("crash-gcc-o0-segv.core"));
    await page.getByRole("textbox", { name: /Program/u }).fill(fixture("crash-gcc-o0"));
    await page.getByRole("button", { name: "Open", exact: true }).click();
    await expect(stack(page)).toContainText("crash_segv", { timeout: 15_000 });

    for (const name of ["Continue", "Step over", "Restart"]) {
      await expect(await debugItem(page, name)).toHaveAttribute("aria-disabled", "true");
      await page.keyboard.press("Escape");
    }
    await expect(await debugItem(page, "Stop")).not.toHaveAttribute("aria-disabled");
    await expect(
      page.getByRole("menuitemcheckbox", { name: "Step by instruction" }),
    ).toBeDisabled();
    await page.keyboard.press("Escape");

    // A step would be refused with a toast; the key sends nothing at all.
    await page.keyboard.press("F10");
    await page.keyboard.press("F11");
    await tab(page, "Stops");
    await expect(stops(page)).toHaveCount(1);
    await button(page, "Stop").click();
    await expect(status(page)).toContainText("No program loaded");
    await expect(toasts(page)).toHaveCount(0);
  });
});
