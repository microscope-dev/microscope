import { readFile } from "node:fs/promises";

import type { Page } from "@playwright/test";

import {
  capture,
  drop,
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  localApp,
  test,
  VIEWPORTS,
} from "./support";

const BASE = capture("shop-base.usprof");
const HEAD = capture("shop-head.usprof");

const scope = (page: Page) => page.getByRole("group", { name: "Capture scope" });
const functions = (page: Page) => page.getByRole("grid", { name: "Top functions" });
const functionNames = (page: Page) =>
  functions(page).locator("[role=row] [aria-colindex='1'][role=gridcell]");

async function showPane(page: Page, title: string) {
  await page.getByRole("tab", { name: title, exact: true }).first().click();
}

test.describe("capture profiler", () => {
  test("microscope web with two captures compares them", async ({ page }) => {
    const app = await localApp([BASE, HEAD]);
    try {
      await page.setViewportSize(VIEWPORTS.desktop);
      await page.goto(app.control);
      await expect(page).toHaveURL(`${app.origin}/app/profiler/local`);
      await expect(scope(page)).toContainText("shop-base.usprof→shop-head.usprof");
      await expect(page.getByRole("application", { name: /against shop-base/u })).toBeVisible();

      await showPane(page, "Top Functions");
      const change = functions(page).getByRole("columnheader", { name: "Change" });
      await expect(change).toBeInViewport();
      const render = functions(page).getByRole("row").filter({ hasText: "render_page" });
      // The head renders twice as slowly, so render_page's share grew.
      await expect(render).toContainText(/\+\d+\.\d pts/u);

      await scope(page).getByLabel("Show").selectOption({ label: "shop-head.usprof only" });
      await expect(page).toHaveURL(/show=head/u);
      await expect(change).toHaveCount(0);
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);

      await page.setViewportSize(VIEWPORTS.phone);
      await expect(scope(page)).toBeVisible();
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });

  test("a dropped capture opens with no server running", async ({ page, local }) => {
    await page.goto(local.control);
    await page.goto(`${local.origin}/app/profiler/local`);
    await expect(page.getByText("Drop a .usprof capture here")).toBeVisible();
    await expect(page.locator("[data-engine]")).toHaveAttribute("data-engine", "ready");

    await local.stop();
    await page.context().setOffline(true);
    await drop(page, [{ name: "shop-head.usprof", bytes: await readFile(HEAD) }]);
    await expect(scope(page)).toContainText("shop-head.usprof");
    await showPane(page, "Top Functions");
    await expect(functionNames(page).first()).toHaveText("render_page");
    await expectAccessible(page);
  });

  test("search narrows the functions and highlights frames", async ({ page }) => {
    const app = await localApp([HEAD]);
    try {
      await page.goto(app.control);
      await showPane(page, "Top Functions");
      await expect(functionNames(page)).toHaveCount(12);
      await scope(page).getByLabel("Search functions").fill("parse");
      await expect(functionNames(page)).toHaveText(["parse_json"]);
      await expect(page).toHaveURL(/q=parse/u);
      await showPane(page, "Flamegraph");
      await expect(page.getByText(/% of samples match/u)).toBeVisible();
    } finally {
      await app.stop();
    }
  });

  test("callers and callees of a function, and its stack filters", async ({ page }) => {
    const app = await localApp([HEAD]);
    try {
      await page.goto(app.control);
      await showPane(page, "Top Functions");
      await functions(page).getByRole("row").filter({ hasText: "alloc" }).dblclick();
      const sandwich = page.getByRole("region", { name: "Callers and callees of alloc" });
      await expect(sandwich).toBeVisible();
      await expect(sandwich.getByRole("application", { name: "Callers of alloc" })).toBeVisible();
      await expect(sandwich.getByRole("application", { name: "Callees of alloc" })).toBeVisible();
      await expectAccessible(page);

      // Focusing on alloc roots every stack there; alloc calls nothing, so it is all that is left.
      await sandwich.getByRole("button", { name: "Focus on it" }).click();
      await expect(page).toHaveURL(/tf=focus%3Aalloc/u);
      await expect(
        scope(page).getByRole("button", { name: "Filter focus on=alloc", exact: true }),
      ).toBeVisible();
      await expect(functionNames(page)).toHaveText(["alloc"]);

      await scope(page).getByRole("button", { name: "Remove filter focus on=alloc" }).click();
      await expect(functionNames(page)).toHaveCount(12);

      await functions(page).getByRole("row").filter({ hasText: "hash_key" }).dblclick();
      await page.getByRole("button", { name: "Hide stacks through it" }).click();
      await expect(functionNames(page).filter({ hasText: "hash_key" })).toHaveCount(0);
      await page.goBack();
      await expect(functionNames(page).filter({ hasText: "hash_key" })).toHaveCount(1);
    } finally {
      await app.stop();
    }
  });

  test("show in flamegraph zooms there, and a reload keeps the zoom", async ({ page }) => {
    const app = await localApp([HEAD]);
    try {
      await page.goto(app.control);
      await showPane(page, "Top Functions");
      await functions(page).getByRole("row").filter({ hasText: "decode_utf8" }).dblclick();
      await page.getByRole("button", { name: "Show in flamegraph" }).click();
      const crumbs = page.getByRole("navigation", { name: "Zoom path" }).first();
      await expect(crumbs.locator("[aria-current=location]")).toHaveText("decode_utf8");
      await expect(page).toHaveURL(/fg=main%3Bserve%3Bhandle_request%3Bparse_json%3Bdecode_utf8/u);

      await page.reload();
      await expect(crumbs.locator("[aria-current=location]")).toHaveText("decode_utf8");
      await expect(crumbs.getByRole("button")).toHaveText([
        "shop-head.usprof",
        "main",
        "serve",
        "handle_request",
        "parse_json",
        "decode_utf8",
      ]);
    } finally {
      await app.stop();
    }
  });

  test("group by line and the bottom-up call tree", async ({ page }) => {
    const app = await localApp([HEAD]);
    try {
      await page.goto(app.control);
      await scope(page).getByLabel("Group by").selectOption("line");
      await showPane(page, "Top Functions");
      await expect(functionNames(page).first()).toHaveText(/^render_page shop\.rs:\d+$/u);

      await scope(page).getByLabel("Group by").selectOption("function");
      await showPane(page, "Call Tree");
      const tree = page.getByRole("tree", { name: "Call tree" });
      await expect(tree.getByRole("treeitem")).toHaveText([/^▸main/u]);
      await page.getByLabel("Bottom-up").check();
      await expect(page).toHaveURL(/tree=bottom/u);
      await expect(tree.getByRole("treeitem").first()).toContainText("render_page");
      const top = tree.getByRole("treeitem").first();
      await top.focus();
      await page.keyboard.press("Enter");
      await expect(top).toHaveAttribute("aria-expanded", "true");
      await expect(tree.getByRole("treeitem", { name: /handle_request/u }).first()).toBeVisible();
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });

  test("compare with picks a base for the open capture", async ({ page, local }) => {
    await page.goto(local.control);
    await page.goto(`${local.origin}/app/profiler/local`);
    await drop(page, [{ name: "shop-head.usprof", bytes: await readFile(HEAD) }]);
    await expect(scope(page)).toContainText("shop-head.usprof");

    const chooser = page.waitForEvent("filechooser");
    await page.getByRole("button", { name: "Profile" }).click();
    await page.getByRole("menuitem", { name: "Compare with…" }).click();
    await (await chooser).setFiles(BASE);
    await expect(scope(page)).toContainText("shop-base.usprof→shop-head.usprof");
    await showPane(page, "Top Functions");
    await expect(functions(page).getByRole("columnheader", { name: "Change" })).toBeVisible();
  });

  test("damaged and cut-short captures say what is wrong", async ({ page, local }) => {
    await page.goto(local.control);
    await page.goto(`${local.origin}/app/profiler/local`);
    await drop(page, [{ name: "notes.usprof", bytes: new TextEncoder().encode("not a capture") }]);
    await expect(page.getByRole("alert")).toContainText("Could not open notes.usprof");
    await expect(page.getByRole("alert")).toContainText("the file is not a microscope capture");
    await expectAccessible(page);

    const whole = await readFile(HEAD);
    await drop(page, [{ name: "cut.usprof", bytes: whole.subarray(0, whole.length / 2) }]);
    await expect(page.getByRole("alert")).toContainText("Could not open cut.usprof");
    await expect(page.getByRole("alert")).toContainText(/damaged|no complete chunk/u);

    // A good capture still opens after the failures.
    await drop(page, [{ name: "shop-head.usprof", bytes: whole }]);
    await expect(scope(page)).toContainText("shop-head.usprof");
    await expect(page.getByRole("alert")).toHaveCount(0);
  });
});
