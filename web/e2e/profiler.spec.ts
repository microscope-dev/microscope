import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";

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

/** The fixture's source path: its debug info names it under microscope web's working directory. */
const SHOP_SOURCE = "/proc/self/cwd/src/shop.rs";

/** A fresh directory for microscope web to run in, holding the fixture's source file. */
async function shopDir(): Promise<string> {
  const dir = await mkdtemp(path.join(tmpdir(), "microscope-e2e-shop-"));
  const lines = Array.from({ length: 70 }, (_, at) => `    step_${at + 1}();`);
  lines[25] = "fn parse_json(body: &[u8]) -> Request {";
  lines[27] = "    let request = serde_json::from_slice(body)?;";
  await mkdir(path.join(dir, "src"));
  await writeFile(path.join(dir, "src", "shop.rs"), lines.join("\n"));
  return dir;
}

async function applyLayout(page: Page, name: string) {
  await page
    .getByRole("group", { name: "Workspace menus" })
    .getByRole("button", { name: "View" })
    .click();
  await page.getByRole("menuitem", { name: `Layout: ${name}` }).click();
}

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
  test("syscall summary, latency heatmap, log, and one call's stack", async ({ page }) => {
    const dir = await shopDir();
    const app = await localApp([HEAD], { cwd: dir });
    try {
      await page.setViewportSize(VIEWPORTS.desktop);
      await page.goto(app.control);
      await applyLayout(page, "Syscalls");
      const summary = page.getByRole("grid", { name: "Syscalls" });
      const names = summary.locator("[role=row] [aria-colindex='1'][role=gridcell]");
      await expect(names).toHaveText(["futex", "read", "openat", "write", "close"]);
      await expect(summary.getByRole("row").filter({ hasText: "openat" })).toContainText(
        /20\s*10/u,
      );
      await expect(page.getByText("120 calls")).toBeVisible();
      await expectAccessible(page);
      await expectNoHorizontalOverflow(page);

      const panel = page.getByRole("tabpanel", { name: "Syscalls" });
      await panel.getByLabel("Group by").selectOption("class");
      await expect(page).toHaveURL(/sg=class/u);
      await expect(names.first()).not.toHaveText("futex");
      await panel.getByLabel("Group by").selectOption("syscall");

      // Opening a row filters the log to that call.
      await summary.getByRole("row").filter({ hasText: "openat" }).dblclick();
      await expect(page).toHaveURL(/sf=trace%3Dopenat/u);
      const log = page.getByRole("grid", { name: "Syscall log" });
      await expect(page.getByText(/^20 lines\./u)).toBeVisible();
      await expect(log.getByRole("row").nth(1)).toContainText("ENOENT");

      await log.getByRole("row").nth(1).dblclick();
      const call = page.getByRole("region", { name: /^Syscall \d+$/u });
      await expect(call.getByRole("list", { name: "Stack" }).getByRole("listitem")).toHaveText([
        "parse_json",
        "handle_request",
        "serve",
        "main",
      ]);
      await expect(call.getByText("serde_json::from_slice")).toBeVisible();
      await expectAccessible(page);

      // A bad filter says why instead of showing stale rows.
      await panel.getByLabel("Syscall filter").fill("trace=nosuchcall");
      await panel.getByLabel("Syscall filter").press("Enter");
      await expect(panel.getByRole("alert")).toContainText("Could not load the syscalls");

      await page.setViewportSize(VIEWPORTS.phone);
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    } finally {
      await app.stop();
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("picking a heatmap column narrows the panes to that time", async ({ page }) => {
    const app = await localApp([HEAD]);
    try {
      await page.goto(app.control);
      await applyLayout(page, "Syscalls");
      await expect(page.getByText("120 calls")).toBeVisible();
      const heatmap = page.getByRole("application", { name: "Syscall latency over time" });
      await heatmap.focus();
      await page.keyboard.press("ArrowRight");
      await page.keyboard.press("Enter");
      await expect(page).toHaveURL(/range=\d+-\d+/u);
      await expect(
        scope(page).getByRole("button", { name: /^Remove filter time=/u }),
      ).toBeVisible();
      await expect(page.getByText("120 calls")).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });

  test("brushing the timeline filters the flamegraph and functions", async ({ page }) => {
    const app = await localApp([HEAD]);
    try {
      await page.setViewportSize(VIEWPORTS.desktop);
      await page.goto(app.control);
      await showPane(page, "Top Functions");
      await expect(functionNames(page).first()).toHaveText("render_page");

      // The first second parses JSON and the second renders pages.
      const timeline = page.getByRole("application", { name: /^Threads of shop-head/u });
      const box = await timeline.boundingBox();
      if (!box) {
        throw new Error("the timeline has no box");
      }
      const y = box.y + 40;
      await page.mouse.move(box.x + box.width * 0.1, y);
      await page.mouse.down();
      await page.mouse.move(box.x + box.width * 0.3, y, { steps: 5 });
      await page.mouse.up();
      await expect(page).toHaveURL(/range=\d+-\d+/u);
      await expect(functionNames(page).first()).toHaveText("parse_json");
      await showPane(page, "Flamegraph");
      await expect(
        page.getByRole("application", { name: "Flamegraph of shop-head.usprof" }),
      ).toBeVisible();

      // The window survives a reload, and removing its chip restores the whole capture.
      await page.reload();
      await showPane(page, "Top Functions");
      await expect(functionNames(page).first()).toHaveText("parse_json");
      await scope(page)
        .getByRole("button", { name: /^Remove filter time=/u })
        .click();
      await expect(page).not.toHaveURL(/range=/u);
      await expect(functionNames(page).first()).toHaveText("render_page");
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });

  test("source shows each line's cost, and says why when a file is missing", async ({ page }) => {
    const dir = await shopDir();
    const app = await localApp([HEAD], { cwd: dir });
    try {
      await page.setViewportSize(VIEWPORTS.desktop);
      await page.goto(app.control);
      await showPane(page, "Top Functions");
      await functions(page).getByRole("row").filter({ hasText: "parse_json" }).dblclick();
      await showPane(page, "Source");
      const source = page.getByRole("region", { name: `Source of ${SHOP_SOURCE}` });
      const hot = source.getByRole("listitem").filter({ hasText: "serde_json::from_slice" });
      await expect(hot).toHaveAttribute("data-hot", "");
      await expect(hot).toContainText(/^28\s*\d+ ms \d+\.\d%/u);
      await expectAccessible(page);

      // alloc's file was never written: its lines still show, by number.
      await showPane(page, "Top Functions");
      await functions(page).getByRole("row").filter({ hasText: "alloc" }).dblclick();
      await showPane(page, "Source");
      const gone = page.getByRole("region", { name: /gone\.rs$/u });
      await expect(gone).toContainText("does not exist on this machine");
      await expect(gone.getByRole("listitem")).toHaveCount(2);
      await expectAccessible(page);
      await page.setViewportSize(VIEWPORTS.phone);
      await expectNoHorizontalOverflow(page);
    } finally {
      await app.stop();
      await rm(dir, { recursive: true, force: true });
    }
  });
});
