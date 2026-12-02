import { spawn } from "node:child_process";
import * as path from "node:path";
import { createInterface } from "node:readline";

import type { Page } from "@playwright/test";

import {
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  localApp,
  root,
  test,
  VIEWPORTS,
} from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);

const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
const button = (page: Page, name: string) =>
  toolbar(page).getByRole("button", { name, exact: true });
const status = (page: Page) => page.locator("main output").first();
const stack = (page: Page) => page.getByRole("list", { name: "Call stack" });

async function launchFromStartPage(page: Page, link: string, program: string, args = "") {
  await page.goto(link);
  await page.getByRole("textbox", { name: "Program", exact: true }).fill(program);
  if (args) {
    await page.getByRole("textbox", { name: "Arguments" }).fill(args);
  }
  await page.getByLabel("Stop at entry").check();
  await page.getByRole("button", { name: "Launch", exact: true }).click();
  await expect(page).toHaveURL(/\/app\/debug\/s\/local(\?|$)/u);
  await expect(status(page)).toContainText("Program loaded, not started");
}

test.describe("debugger execution", () => {
  test("launch from the start page, step, and run to the end", async ({ page, local }) => {
    await launchFromStartPage(page, local.control, fixture("basic"));
    await expectAccessible(page);

    await button(page, "Start").click();
    await expect(status(page)).toContainText("Stopped");
    await expect(stack(page).getByRole("button").first()).toContainText("_start");
    // One page is one connection, however often panes read it.
    await expect(status(page)).toContainText("Only you");

    await page.getByRole("tab", { name: "Stops" }).click();
    await expect(page.getByRole("list", { name: "Stop history" })).toContainText("Entry");

    // _start has no lines to step by, so step one instruction.
    await toolbar(page).getByLabel("By instruction").check();
    await button(page, "Step into").click();
    await expect(
      page.getByRole("list", { name: "Stop history" }).getByRole("listitem"),
    ).toHaveCount(2);
    await expect(
      page.getByRole("list", { name: "Stop history" }).getByRole("listitem").first(),
    ).toContainText("Step");

    await page.getByRole("tab", { name: "Threads" }).click();
    await expect(page.getByRole("list", { name: "Threads" }).getByRole("button")).toHaveCount(1);

    // F5 continues, as in other debuggers.
    await page.keyboard.press("F5");
    await expect(status(page)).toContainText("Program ended");
    await expect(button(page, "Continue")).toBeDisabled();
    await expect(page.getByRole("tabpanel", { name: "Threads" })).toContainText(
      "The program ended.",
    );
  });

  test("what the program prints shows in Output, and a C program has no tasks", async ({
    page,
  }) => {
    // It prints READY, then finds no byte on its input and ends.
    const app = await localApp(["--stop-at-entry", fixture("attach")]);
    try {
      await page.goto(app.control);
      await button(page, "Start").click();
      await expect(stack(page)).toContainText("_start");
      await page.getByRole("tab", { name: "Tasks" }).click();
      await expect(page.getByRole("tabpanel", { name: "Tasks" })).toContainText(
        "No runtime tasks.",
      );

      await button(page, "Continue").click();
      await expect(status(page)).toContainText("Program ended");
      await page.getByRole("tab", { name: "Output" }).click();
      const output = page.getByRole("log", { name: "Program output" });
      await expect(output).toContainText("READY");
      await page
        .getByRole("tabpanel", { name: "Output" })
        .getByRole("button", { name: "Clear" })
        .click();
      await expect(output).not.toContainText("READY");
    } finally {
      await app.stop();
    }
  });

  test("a program that crashes stops at the signal and then ends", async ({ page, local }) => {
    await launchFromStartPage(page, local.control, fixture("crash-gcc-o0"));
    await button(page, "Start").click();
    await expect(status(page)).toContainText("Stopped");
    await button(page, "Continue").click();

    // The SIGSEGV stops the program where it faulted.
    await expect(stack(page)).toContainText("crash_segv", { timeout: 10_000 });
    await page.getByRole("tab", { name: "Stops" }).click();
    await expect(
      page.getByRole("list", { name: "Stop history" }).getByRole("listitem").first(),
    ).toContainText(/Signal|Exception/u);

    await button(page, "Continue").click();
    await expect(status(page)).toContainText("Program ended");
    await expect(stack(page)).toHaveCount(0);
  });

  test("a launch that fails says why and stays on the start page", async ({ page, local }) => {
    await page.goto(local.control);
    await page.getByRole("textbox", { name: "Program", exact: true }).fill("/no/such/program");
    await page.getByRole("button", { name: "Launch", exact: true }).click();
    await expect(page.getByRole("alert")).toContainText("/no/such/program");
    await expect(page).toHaveURL(/\/app\/debug\/start$/u);

    await page.getByRole("textbox", { name: "Arguments" }).fill('"unclosed');
    await page.getByRole("textbox", { name: "Program", exact: true }).fill(fixture("basic"));
    await page.getByRole("button", { name: "Launch", exact: true }).click();
    await expect(page.getByRole("alert")).toContainText("unclosed quote");
  });

  test("attach to a running process from the picker", async ({ page, local }) => {
    const target = spawn(fixture("attach"), [], { stdio: ["pipe", "pipe", "ignore"] });
    try {
      await new Promise<void>((ready, failed) => {
        createInterface({ input: target.stdout }).on("line", (line) => {
          if (line === "READY") {
            ready();
          }
        });
        target.on("error", failed);
        target.on("exit", (code) => failed(new Error(`attach exited with ${code} before READY`)));
      });
      await page.goto(local.control);
      await page.getByRole("tab", { name: "Attach to a process" }).click();
      await page.getByLabel("Search processes").fill(String(target.pid));
      const row = page.getByRole("list", { name: "Processes" }).getByRole("button");
      await expect(row).toHaveCount(1);
      await expect(row).toContainText("attach");
      await expectAccessible(page);
      await row.click();

      await expect(page).toHaveURL(/\/app\/debug\/s\/local(\?|$)/u);
      await expect(status(page)).toContainText("Stopped");
      // Blocked in read(2), waiting for its release byte.
      await expect(stack(page)).toContainText("main");
    } finally {
      target.kill("SIGKILL");
    }
  });

  test("open a core dump and read its stack", async ({ page, local }) => {
    await page.goto(local.control);
    await page.getByRole("tab", { name: "Open a core dump" }).click();
    await page.getByRole("textbox", { name: "Core dump" }).fill(fixture("crash-gcc-o0-segv.core"));
    await page.getByRole("textbox", { name: /Program/u }).fill(fixture("crash-gcc-o0"));
    await page.getByRole("button", { name: "Open", exact: true }).click();
    await expect(page).toHaveURL(/\/app\/debug\/s\/local(\?|$)/u);
    // Loading the core's program and libraries can take a few seconds under parallel load.
    await expect(stack(page)).toContainText("crash_segv", { timeout: 15_000 });
    await expect(toolbar(page)).toContainText("Core dump: read only");
    await expect(button(page, "Step over")).toBeDisabled();
    await expect(button(page, "Continue")).toBeDisabled();
    await expect(button(page, "Stop")).toBeEnabled();
  });

  test("a viewer sees the stack but cannot run the program", async ({ page, browser }) => {
    const app = await localApp(["--stop-at-entry", fixture("basic")]);
    try {
      await page.goto(app.control);
      await button(page, "Start").click();
      await expect(stack(page)).toContainText("_start");

      const other = await browser.newContext();
      const viewer = await other.newPage();
      await viewer.goto(app.view);
      await expect(stack(viewer)).toContainText("_start");
      await expect(button(viewer, "Continue")).toBeDisabled();
      await expect(button(viewer, "Step over")).toBeDisabled();
      await other.close();
    } finally {
      await app.stop();
    }
  });

  for (const [name, size] of Object.entries(VIEWPORTS)) {
    test(`${name} start page and workspace have no sideways scroll`, async ({ page, local }) => {
      await page.setViewportSize(size);
      await page.goto(local.control);
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
      await page.goto(`${local.origin}/app/debug/s/local`);
      await expect(status(page)).toContainText("No program loaded");
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    });
  }
});
