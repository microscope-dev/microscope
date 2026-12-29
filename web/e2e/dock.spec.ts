import { expect, showPane, test, VIEWPORTS } from "./support";

const visiblePanes = (page: import("@playwright/test").Page) =>
  page
    .locator("[data-pane]:not([hidden])")
    .evaluateAll((nodes) => nodes.map((node) => (node as HTMLElement).dataset.pane).toSorted());

test.describe("workspace dock", () => {
  test("Balanced fits all four tab groups at the smallest desktop width", async ({
    page,
    local,
  }) => {
    await page.setViewportSize({ ...VIEWPORTS.desktop, width: 1024 });
    await page.goto(`${local.origin}/app/debug/s/local`);
    const strips = page.getByRole("tablist", { name: "Panes" });
    await expect(strips).toHaveCount(4);
    const groups = [
      ["Source"],
      ["Console", "Output"],
      ["Variables", "Watch", "Drawings", "Registers"],
      ["Call Stack", "Breakpoints", "Threads", "Tasks"],
    ];
    for (const [i, labels] of groups.entries()) {
      const tabs = strips.nth(i).getByRole("tab");
      await expect(tabs).toHaveCount(labels.length);
      for (const [j, label] of labels.entries()) {
        await expect(tabs.nth(j)).toHaveAccessibleName(label);
        await expect(tabs.nth(j)).toBeInViewport({ ratio: 1 });
      }
    }
    const split = (name: string) => page.getByRole("separator", { name: `Resize ${name}` });
    await expect(split("Source, Console and Variables, Call Stack")).toHaveAttribute(
      "aria-valuenow",
      "63",
    );
    await expect(split("Source and Console")).toHaveAttribute("aria-valuenow", "72");
    await expect(split("Variables and Call Stack")).toHaveAttribute("aria-valuenow", "61");

    await showPane(page, "Memory");
    await expect(page.getByRole("tabpanel", { name: "Memory" })).toBeVisible();
  });

  test("desktop: drag a pane to a new edge, reload keeps it, presets and reset restore", async ({
    page,
    local,
  }) => {
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(page.getByRole("tab", { name: "Source" })).toBeVisible();
    const balanced = ["console", "source", "stack", "variables"];
    expect(await visiblePanes(page)).toEqual(balanced);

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

    const menus = page.getByRole("group", { name: "Workspace menus" });
    await menus.getByRole("button", { name: "View" }).click();
    await page.getByRole("menuitem", { name: "Layout: Runtime first" }).click();
    await expect(page.getByRole("tabpanel", { name: "Drawings" })).toBeVisible();
    expect(await visiblePanes(page)).toHaveLength(6);

    await menus.getByRole("button", { name: "View" }).click();
    await page.getByRole("menuitem", { name: "Layout: Low level" }).click();
    await expect(page.getByRole("tabpanel", { name: "Disassembly" })).toBeVisible();
    await expect(page.getByRole("tabpanel", { name: "Registers" })).toBeVisible();

    await menus.getByRole("button", { name: "View" }).click();
    await page.getByRole("menuitem", { name: "Reset layout" }).click();
    await expect(page.getByRole("tabpanel", { name: "Source" })).toBeVisible();
    expect(await visiblePanes(page)).toEqual(balanced);
    await expect(page.getByRole("tab")).toHaveCount(11);
  });

  test("tablet shows two panes and phone shows one with a bottom switcher", async ({
    page,
    local,
  }) => {
    await page.setViewportSize(VIEWPORTS.tablet);
    await page.goto(`${local.origin}/app/debug/s/local`);
    await expect(page.getByRole("tablist", { name: "Panes" })).toHaveCount(2);
    const initial = await visiblePanes(page);
    expect(initial).toHaveLength(2);
    await page
      .getByRole("tablist", { name: "Panes" })
      .nth(1)
      .getByRole("tab", { name: "Console" })
      .click();
    expect(await visiblePanes(page)).toContain("console");

    await page.setViewportSize(VIEWPORTS.phone);
    const switcher = page.getByRole("tablist", { name: "Panes" });
    await expect(switcher).toHaveCount(1);
    // A phone shows the tablet's left pane.
    expect(initial).toContain((await visiblePanes(page))[0]);
    for (const tab of await switcher.getByRole("tab").all()) {
      const each = await tab.boundingBox();
      expect(each?.height).toBeGreaterThanOrEqual(44);
    }
    // The switcher sits at the bottom of the screen.
    const bar = await switcher.boundingBox();
    expect((bar?.y ?? 0) + (bar?.height ?? 0)).toBeCloseTo(VIEWPORTS.phone.height, 0);
    await switcher.getByRole("tab", { name: "Watch" }).click();
    expect(await visiblePanes(page)).toEqual(["watch"]);
    await switcher.getByRole("tab", { name: "Drawings" }).click();
    expect(await visiblePanes(page)).toEqual(["drawings"]);
    await showPane(page, "Memory");
    expect(await visiblePanes(page)).toEqual(["memory"]);
  });
});
