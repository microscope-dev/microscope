import * as path from "node:path";

import type { Page } from "@playwright/test";

import { expect, localApp, pieSymbolAddress, root, showPane, test } from "./support";

const records = path.join(root, "build", "test-programs", "records-c-gcc-o0");
/** `global_record`, which `record` points at. Fixed, since the debugger turns off address randomization. */
const RECORD = pieSymbolAddress(records, "global_record");

const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
const stack = (page: Page) => page.getByRole("list", { name: "Call stack" });
const variables = (page: Page) => page.getByRole("group", { name: "Variables" });
const tab = (page: Page, name: string) => page.getByRole("tab", { name, exact: true }).click();

/** Stops in inspect_records(&global_record, …), where record->inner.signed_value is -7. */
async function stopInRecords(page: Page, link: string) {
  await page.goto(link);
  await tab(page, "Breakpoints");
  const fn = page.getByRole("textbox", { name: "Function to break in" });
  await fn.fill("inspect_records");
  await fn.press("Enter");
  await toolbar(page).getByRole("button", { name: "Start", exact: true }).click();
  await tab(page, "Call Stack");
  await expect(stack(page).getByRole("button").first()).toContainText("inspect_records");
}

async function openInner(page: Page) {
  await tab(page, "Variables");
  await variables(page).getByRole("button", { name: "Open record", exact: true }).click();
  await variables(page).getByRole("button", { name: "Open inner", exact: true }).click();
}

test.describe("debugger values", () => {
  test("open a nested struct, change a field, and a bad value says why", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopInRecords(page, app.control);
      await openInner(page);
      const signed = variables(page).getByRole("button", { name: /^signed_value = -7\./u });
      await expect(signed).toBeVisible();
      await expect(variables(page)).toContainText("unsigned_value");

      await signed.dblclick();
      const box = page.getByRole("textbox", { name: "New value of signed_value" });
      await box.fill("-9");
      await box.press("Enter");
      // The tree reads the value back from the program, so -9 here means it was written.
      await expect(
        variables(page).getByRole("button", { name: /^signed_value = -9\./u }),
      ).toBeVisible();
      // Source's inline hints and the Console read it back too.
      await tab(page, "Console");
      const input = page.getByRole("combobox", { name: "Console input" });
      await input.fill("record->inner.signed_value");
      await input.press("Enter");
      await expect(page.getByRole("log", { name: "Console output" })).toContainText("-9");

      await tab(page, "Variables");
      await variables(page)
        .getByRole("button", { name: /^signed_value = -9\./u })
        .dblclick();
      await box.fill('"x');
      await box.press("Enter");
      await expect(page.getByRole("alert").filter({ hasText: "closing" })).toBeVisible();
      await box.press("Escape");
      await expect(box).toBeHidden();

      // The debugger marks arrays read only, so they offer no edit.
      await expect(variables(page).getByText("[<2 elements>]")).toBeVisible();
      await expect(variables(page).getByRole("button", { name: /^values = /u })).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });

  test("watch expressions evaluate at the stop and a bad one shows its error", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopInRecords(page, app.control);
      await tab(page, "Watch");
      const add = page.getByRole("textbox", { name: "Watch expression" });
      await add.fill("record->inner.unsigned_value");
      await add.press("Enter");
      await add.fill("nope +");
      await add.press("Enter");
      const watch = page.getByRole("group", { name: "Watch" });
      await expect(watch.locator("li").first()).toContainText("uint32_t");
      await expect(watch.locator("li").first()).toContainText("9");
      await expect(watch.locator("li").nth(1)).toContainText("expected an operand");

      // The list lasts a reload, and is evaluated again at the stop.
      await page.reload();
      await tab(page, "Watch");
      await expect(watch.locator("li")).toHaveCount(2);
      await expect(watch.locator("li").first()).toContainText("uint32_t");
      await expect(watch.locator("li").nth(1)).toContainText("expected an operand");
      await page.getByRole("button", { name: "Remove nope +" }).click();
      await expect(watch.locator("li")).toHaveCount(1);
    } finally {
      await app.stop();
    }
  });

  test("memory opens at a value, reads its bytes, writes them, and shows unreadable memory", async ({
    page,
  }) => {
    const app = await localApp([records]);
    try {
      await stopInRecords(page, app.control);
      await tab(page, "Variables");
      await variables(page).getByRole("button", { name: "Memory of record", exact: true }).click();
      const row = page.locator(`[data-address='${RECORD}']`);
      await expect(row).toBeInViewport();
      // -7 and 9 as little-endian int32s.
      await expect(row).toContainText("f9ffffff09000000");
      const read = page.locator("dl[aria-label='Selected bytes']");
      await expect(read).toContainText("i32-7");

      await page.getByRole("textbox", { name: "Bytes to write" }).fill("2a 00 00 00");
      await page.getByRole("button", { name: "Write", exact: true }).click();
      await expect(row).toContainText("2a00000009000000");
      await openInner(page);
      await expect(
        variables(page).getByRole("button", { name: /^signed_value = 42\./u }),
      ).toBeVisible();

      await tab(page, "Memory");
      const at = page.getByRole("textbox", { name: "Address or expression" });
      await at.fill("0x10");
      await at.press("Enter");
      await expect(page.locator("[data-address='0x10']")).toContainText("??????");
      await expect(page.getByText("These bytes cannot be read.")).toBeVisible();

      await at.fill("no_such_thing");
      await at.press("Enter");
      await expect(page.getByRole("alert")).toContainText("no_such_thing");
    } finally {
      await app.stop();
    }
  });

  test("the console completes with Tab, runs commands, and reports bad input", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopInRecords(page, app.control);
      await tab(page, "Console");
      const input = page.getByRole("combobox", { name: "Console input" });
      await input.fill("*rec");
      await input.press("Tab");
      const list = page.getByRole("listbox", { name: "Completions" });
      await expect(list.getByRole("option")).toHaveText(["record", "records"]);
      await input.press("ArrowDown");
      await input.press("Enter");
      await expect(input).toHaveValue("*records");
      await expect(list).toBeHidden();

      await input.fill("*record");
      await input.press("Enter");
      const log = page.getByRole("log", { name: "Console output" });
      await log.getByRole("button", { name: "Open *record", exact: true }).click();
      await expect(log).toContainText("inner");

      await input.fill("bt");
      await input.press("Enter");
      await expect(log).toContainText("#1");
      await input.fill("1 +");
      await input.press("Enter");
      await expect(log.getByRole("alert")).toContainText("expected an operand");

      // Up brings back the last line.
      await input.press("ArrowUp");
      await expect(input).toHaveValue("1 +");
    } finally {
      await app.stop();
    }
  });

  test("registers, signals, and modules show the stopped program", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopInRecords(page, app.control);
      await showPane(page, "Registers");
      const registers = page.getByRole("group", { name: "Registers" });
      await expect(registers).toContainText("rsp");
      await expect(registers).not.toContainText("Plot");
      await expect(registers.locator("svg")).toHaveCount(0);
      await showPane(page, "Modules");
      await expect(page.getByRole("grid", { name: "Modules" })).toContainText("libc.so.6");
      await showPane(page, "Signals");
      const routine = page.getByRole("checkbox", { name: "Routine signals" });
      await expect(routine).not.toBeChecked();
      await expect(page.getByRole("checkbox", { name: "Fatal signals" })).toBeChecked();
      await routine.check();
      const only = page.getByRole("textbox", { name: "Only these, for Routine signals" });
      await only.fill("SIGNOPE");
      await only.press("Enter");
      await expect(page.getByRole("alert")).toContainText("SIGNOPE");
    } finally {
      await app.stop();
    }
  });

  test("a viewer reads values but cannot change them", async ({ page, browser }) => {
    const app = await localApp([records]);
    try {
      await stopInRecords(page, app.control);
      await showPane(page, "Signals");
      await page.getByRole("checkbox", { name: "Routine signals" }).check();

      const viewer = await browser.newPage();
      try {
        await viewer.goto(app.view);
        await expect(stack(viewer).getByRole("button").first()).toContainText("inspect_records");
        await openInner(viewer);
        // Read only: the value is text, not a button to edit.
        await expect(variables(viewer).getByText("-7", { exact: true })).toBeVisible();
        await expect(
          variables(viewer).getByRole("button", { name: /signed_value =/u }),
        ).toHaveCount(0);
        await tab(viewer, "Console");
        await expect(viewer.getByRole("combobox", { name: "Console input" })).toBeDisabled();
        // Memory reads, but offers no write.
        await variables(viewer)
          .getByRole("button", { name: "Memory of record", exact: true })
          .click();
        await expect(viewer.locator(`[data-address='${RECORD}']`)).toContainText("f9ffffff");
        await expect(viewer.getByRole("textbox", { name: "Bytes to write" })).toHaveCount(0);
        await tab(viewer, "Breakpoints");
        await expect(viewer.getByRole("textbox", { name: "Function to break in" })).toBeDisabled();
        await expect(viewer.getByRole("textbox", { name: "Expression to watch" })).toBeDisabled();
        // The controller's signal choice reached this page.
        await showPane(viewer, "Signals");
        await expect(viewer.getByRole("checkbox", { name: "Routine signals" })).toBeChecked();
        await expect(viewer.getByRole("checkbox", { name: "Routine signals" })).toBeDisabled();
      } finally {
        await viewer.close();
      }
    } finally {
      await app.stop();
    }
  });
});
