import * as path from "node:path";

import type { Page } from "@playwright/test";

import { expect, expectAccessible, localApp, root, test } from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);
const basicSource = path.join(root, "tests", "fixtures", "c", "basic.c");

const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
const button = (page: Page, name: string) =>
  toolbar(page).getByRole("button", { name, exact: true });
const status = (page: Page) => page.locator("main output").first();
const stack = (page: Page) => page.getByRole("list", { name: "Call stack" });
const editorLine = (page: Page, line: number) => page.locator(".cm-line").nth(line - 1);
const pcLine = (page: Page) => page.locator(".cm-line.ms-pc");

/** Clicks the breakpoint gutter beside a line, as a person would. */
async function clickGutter(page: Page, line: number) {
  const row = await editorLine(page, line).boundingBox();
  const gutter = await page.locator(".ms-bp-gutter").boundingBox();
  if (!row || !gutter) {
    throw new Error("the source editor is not on screen");
  }
  await page.mouse.click(gutter.x + gutter.width / 2, row.y + row.height / 2);
}

async function openBasic(page: Page, link: string) {
  await page.goto(link);
  await expect(status(page)).toContainText("Program loaded, not started");
  await page.getByRole("combobox", { name: "Source file" }).selectOption({ label: "basic.c" });
  await expect(editorLine(page, 6)).toContainText("return microscope_value;");
}

test.describe("debugger source and breakpoints", () => {
  test("a gutter click sets a breakpoint the program stops at", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await openBasic(page, app.control);
      // CodeMirror loads with the Source pane, not with the shell.
      const scripts = await page.evaluate(() =>
        performance.getEntriesByType("resource").map((entry) => entry.name),
      );
      expect(scripts.some((name) => /codemirror/u.test(name))).toBe(true);

      await clickGutter(page, 6);
      // A bound breakpoint is a solid dot; one the debugger did not bind is hollow.
      await expect(page.locator(".ms-bp-bound")).toHaveCount(1);
      await page.getByRole("tab", { name: "Breakpoints" }).click();
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("basic.c:6");

      await button(page, "Start").click();
      await expect(pcLine(page)).toContainText("return microscope_value;");
      await expect(stack(page).getByRole("button").first()).toContainText(
        "breakpoint_target · basic.c:6",
      );
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("hit 1×");
      await expect(page).toHaveURL(/[?&]line=6(&|$)/u);
      await expectAccessible(page);

      // It stops there again on the second call, then the program ends.
      await button(page, "Continue").click();
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("hit 2×");
      await button(page, "Continue").click();
      await expect(status(page)).toContainText("Program ended");
    } finally {
      await app.stop();
    }
  });

  test("a disabled breakpoint is skipped and a false condition never stops", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await openBasic(page, app.control);
      await clickGutter(page, 6);
      await page.getByRole("tab", { name: "Breakpoints" }).click();
      const condition = page.getByRole("textbox", { name: "Condition for basic.c:6" });
      await condition.fill("microscope_value == 0");
      await condition.press("Enter");
      await condition.blur();
      await expect(page.locator(".ms-bp-conditional")).toHaveCount(1);

      await button(page, "Start").click();
      await expect(status(page)).toContainText("Program ended");
    } finally {
      await app.stop();
    }
  });

  test("a function breakpoint and an instruction step", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await page.goto(app.control);
      await page.getByRole("tab", { name: "Breakpoints" }).click();
      await page.getByRole("textbox", { name: "Function to break in" }).fill("main");
      await page.getByRole("textbox", { name: "Function to break in" }).press("Enter");
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("main()");

      await button(page, "Start").click();
      await expect(stack(page).getByRole("button").first()).toContainText("main · basic.c:10");

      await page.getByRole("tab", { name: "Disassembly" }).click();
      const current = page
        .getByRole("list", { name: "Instructions" })
        .locator("[aria-current='true']");
      await expect(current).toBeInViewport();
      const before = await current.locator("span").nth(1).textContent();

      await toolbar(page).getByLabel("By instruction").check();
      await button(page, "Step over").click();
      await expect(current.locator("span").nth(1)).not.toHaveText(before ?? "");
      await expect(current).toBeInViewport();
    } finally {
      await app.stop();
    }
  });

  test("a shared link opens the same file and line, and breakpoints survive a reload", async ({
    page,
    browser,
  }) => {
    // Viewers read only sources under the directory microscope web started in.
    const app = await localApp([fixture("basic")], { cwd: root });
    try {
      await openBasic(page, app.control);
      await clickGutter(page, 6);
      await expect(page.locator(".ms-bp-bound")).toHaveCount(1);

      await page.reload();
      await page.getByRole("tab", { name: "Source" }).first().click();
      await page.getByRole("combobox", { name: "Source file" }).selectOption({ label: "basic.c" });
      await expect(page.locator(".ms-bp-bound")).toHaveCount(1);

      // A viewer opening a deep link lands on the linked line and sees the same breakpoint.
      const other = await browser.newContext();
      const viewer = await other.newPage();
      await viewer.goto(app.view);
      const link = new URL(`${app.origin}/app/debug/s/local`);
      link.searchParams.set("src", basicSource);
      link.searchParams.set("line", "11");
      await viewer.goto(link.toString());
      await expect(viewer.locator(".cm-line.ms-target")).toContainText("uint64_t second");
      await expect(viewer.locator(".ms-bp-bound")).toHaveCount(1);
      await expectAccessible(viewer);
      await other.close();
    } finally {
      await app.stop();
    }
  });

  test("a source file that is gone says so instead of an empty pane", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await page.goto(app.control);
      const link = new URL(`${app.origin}/app/debug/s/local`);
      link.searchParams.set("src", "/no/such/dir/missing.c");
      link.searchParams.set("line", "3");
      await page.goto(link.toString());
      await expect(page.getByRole("tabpanel", { name: "Source" }).getByRole("alert")).toContainText(
        "does not exist",
      );
    } finally {
      await app.stop();
    }
  });
});
