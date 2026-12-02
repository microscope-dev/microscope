import {
  capture,
  expect,
  expectAccessible,
  expectNoHorizontalOverflow,
  localApp,
  test,
  VIEWPORTS,
} from "./support";

const visiblePanes = (page: import("@playwright/test").Page) =>
  page
    .locator("[data-pane]:not([hidden])")
    .evaluateAll((nodes) => nodes.map((node) => (node as HTMLElement).dataset.pane).toSorted());

test.describe("workspace dock", () => {
  test("desktop: drag a pane to a new edge, reload keeps it, presets and reset restore", async ({
    page,
    local,
  }) => {
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(page.getByRole("tab", { name: "Source" })).toBeVisible();
    expect(await visiblePanes(page)).toEqual([
      "console",
      "drawings",
      "source",
      "stack",
      "threads",
      "variables",
    ]);

    // Drag Watch out of the Variables group onto the right edge of the Source pane.
    const source = page.getByRole("tabpanel", { name: "Source" });
    const box = await source.boundingBox();
    if (!box) {
      throw new Error("Source pane has no box");
    }
    await page.getByRole("tab", { name: "Watch" }).dragTo(source, {
      targetPosition: { x: box.width - 4, y: box.height / 2 },
    });
    await expect(page.getByRole("tabpanel", { name: "Watch" })).toBeVisible();
    const watch = await page.getByRole("tabpanel", { name: "Watch" }).boundingBox();
    expect(watch?.x).toBeGreaterThan(box.x);
    expect(watch?.x).toBeLessThan(box.x + box.width);

    await page.reload();
    await expect(page.getByRole("tabpanel", { name: "Watch" })).toBeVisible();
    for (const theme of ["light", "dark"] as const) {
      await page.evaluate((each) => {
        document.documentElement.dataset.theme = each;
      }, theme);
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    }

    const menus = page.getByRole("group", { name: "Workspace menus" });
    await menus.getByRole("button", { name: "View" }).click();
    await page.getByRole("menuitem", { name: "Layout: Low level" }).click();
    await expect(page.getByRole("tabpanel", { name: "Disassembly" })).toBeVisible();
    await expect(page.getByRole("tabpanel", { name: "Registers" })).toBeVisible();

    await menus.getByRole("button", { name: "View" }).click();
    await page.getByRole("menuitem", { name: "Reset layout" }).click();
    await expect(page.getByRole("tabpanel", { name: "Source" })).toBeVisible();
    await expect(page.getByRole("tabpanel", { name: "Watch" })).toBeHidden();
  });

  test("tablet shows two panes and phone shows one with a bottom switcher", async ({ page }) => {
    // The capture profiler is the sample workspace: it opens with real panes and no program.
    const app = await localApp([capture("shop-head.usprof")]);
    try {
      await page.setViewportSize(VIEWPORTS.tablet);
      await page.goto(app.control);
      await expect(page.getByRole("tablist", { name: "Panes" })).toHaveCount(2);
      expect(await visiblePanes(page)).toEqual(["flamegraph", "timeline"]);
      await page
        .getByRole("tablist", { name: "Panes" })
        .nth(1)
        .getByRole("tab", { name: "Call Tree" })
        .click();
      expect(await visiblePanes(page)).toEqual(["timeline", "tree"]);
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);

      await page.setViewportSize(VIEWPORTS.phone);
      const switcher = page.getByRole("tablist", { name: "Panes" });
      await expect(switcher).toHaveCount(1);
      // A phone shows the tablet's left pane.
      expect(await visiblePanes(page)).toEqual(["timeline"]);
      for (const tab of await switcher.getByRole("tab").all()) {
        const each = await tab.boundingBox();
        expect(each?.height).toBeGreaterThanOrEqual(44);
      }
      // The switcher sits at the bottom of the screen.
      const bar = await switcher.boundingBox();
      expect((bar?.y ?? 0) + (bar?.height ?? 0)).toBeCloseTo(VIEWPORTS.phone.height, 0);
      await switcher.getByRole("tab", { name: "Top Functions" }).click();
      expect(await visiblePanes(page)).toEqual(["functions"]);
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    } finally {
      await app.stop();
    }
  });
});
