import { copyFileSync, mkdirSync, readFileSync } from "node:fs";
import * as path from "node:path";

import type { Page } from "@playwright/test";

import {
  enableInstructionStepping,
  expect,
  localApp,
  root,
  showPane,
  test,
  VIEWPORTS,
} from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);
/** Where the test programs were built: their debug info names sources there, not in a worktree. */
const built =
  process.platform === "darwin"
    ? root
    : (/^checkout=(.+)$/mu.exec(
        readFileSync(
          path.join(root, "build", "test-programs", ".stamps", "build__test-programs__basic.stamp"),
          "utf8",
        ),
      )?.[1] ?? root);
const basicSource = path.join(built, "tests", "fixtures", "c", "basic.c");

const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
const button = (page: Page, name: string) =>
  toolbar(page).getByRole("button", { name, exact: true });
const status = (page: Page) => page.locator("main output").first();
const tab = (page: Page, name: string) => page.getByRole("tab", { name, exact: true }).click();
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
  await expect(page.getByRole("tab", { name: "basic.c" })).toBeVisible();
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
      await tab(page, "Breakpoints");
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("basic.c:6");

      await button(page, "Start").click();
      await expect(pcLine(page)).toContainText("return microscope_value;");
      await tab(page, "Call Stack");
      await expect(stack(page).getByRole("button").first()).toContainText(
        "breakpoint_target at basic.c:6",
      );
      await tab(page, "Breakpoints");
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("hit 1×");
      await expect(page).toHaveURL(/[?&]line=6(&|$)/u);

      // It stops there again on the second call, then the program ends.
      await button(page, "Continue").click();
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("hit 2×");
      await button(page, "Continue").click();
      await expect(status(page)).toContainText("Program ended");
    } finally {
      await app.stop();
    }
  });

  test("run controls and a 64-bit local fit in narrow layouts", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await openBasic(page, app.control);
      await clickGutter(page, 12);
      await expect(page.locator(".ms-bp-bound")).toHaveCount(1);
      await button(page, "Start").click();
      await expect(pcLine(page)).toContainText("return first");

      for (const size of [{ ...VIEWPORTS.desktop, width: 1024 }, VIEWPORTS.phone]) {
        await page.setViewportSize(size);
        await tab(page, "Variables");
        await expect(button(page, "Continue")).toBeEnabled();
        const controls = toolbar(page).getByRole("button");
        await expect(controls).toHaveCount(7);
        for (const control of await controls.all()) {
          await expect(control).toBeInViewport({ ratio: 1 });
          expect(await control.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
        }
        const first = page.getByRole("button", { name: /^first = 1234605616436508552/u });
        await expect(first).toBeVisible();
        expect(await first.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
      }

      const locals = page.getByRole("button", { name: "Locals", exact: true });
      await locals.click();
      await expect(locals).toHaveAttribute("aria-expanded", "false");
      await expect(page.getByRole("button", { name: /^first = /u })).toBeHidden();
    } finally {
      await app.stop();
    }
  });

  test("a disabled breakpoint is skipped", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await openBasic(page, app.control);
      await clickGutter(page, 6);
      await expect(page.locator(".ms-bp-bound")).toHaveCount(1);
      await tab(page, "Breakpoints");
      await page.getByRole("checkbox", { name: "Enable basic.c:6" }).uncheck();
      await expect(page.locator(".ms-bp-off")).toHaveCount(1);

      await button(page, "Start").click();
      await expect(status(page)).toContainText("Program ended");
    } finally {
      await app.stop();
    }
  });

  test("a breakpoint stops only where its condition holds", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await openBasic(page, app.control);
      await clickGutter(page, 6);
      await clickGutter(page, 11);
      await expect(page.locator(".ms-bp-bound")).toHaveCount(2);
      await tab(page, "Breakpoints");
      for (const [line, holds] of [
        [6, "microscope_value == 0"],
        [11, "first == microscope_value"],
      ] as const) {
        const condition = page.getByRole("textbox", { name: `Condition for basic.c:${line}` });
        await condition.fill(holds);
        await condition.press("Enter");
        await condition.blur();
      }
      await expect(page.locator(".ms-bp-conditional")).toHaveCount(2);

      // Line 6 runs first, but its condition is false; line 11's is true.
      await button(page, "Start").click();
      await tab(page, "Call Stack");
      await expect(stack(page).getByRole("button").first()).toContainText("main at basic.c:11");
      await button(page, "Continue").click();
      await expect(status(page)).toContainText("Program ended");
    } finally {
      await app.stop();
    }
  });

  test("a function breakpoint and an instruction step", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await page.goto(app.control);
      await tab(page, "Breakpoints");
      await page.getByRole("textbox", { name: "Function to break in" }).fill("main");
      await page.getByRole("textbox", { name: "Function to break in" }).press("Enter");
      await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText("main()");

      await button(page, "Start").click();
      await tab(page, "Call Stack");
      await expect(stack(page).getByRole("button").first()).toContainText("main at basic.c:10");

      await showPane(page, "Disassembly");
      const current = page
        .getByRole("list", { name: "Instructions" })
        .locator("[aria-current='true']");
      await expect(current).toBeInViewport();
      const before = await current.locator("span").nth(1).textContent();
      expect(before).toMatch(/^0x/u);

      await enableInstructionStepping(page);
      await button(page, "Step over").click();
      await expect(current.locator("span").nth(1)).not.toHaveText(before ?? "");
      await expect(current).toBeInViewport();
    } finally {
      await app.stop();
    }
  });

  test("an instruction breakpoint stops at its address, and a deleted one does not", async ({
    page,
  }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await page.goto(app.control);
      await tab(page, "Breakpoints");
      await page.getByRole("textbox", { name: "Function to break in" }).fill("main");
      await page.getByRole("textbox", { name: "Function to break in" }).press("Enter");
      await button(page, "Start").click();
      await tab(page, "Call Stack");
      await expect(stack(page).getByRole("button").first()).toContainText("main at basic.c:10");

      await showPane(page, "Disassembly");
      const listing = page.getByRole("list", { name: "Instructions" });
      const current = listing.locator("[aria-current='true']");
      await expect(current).toBeVisible();
      // A few instructions on, still before the first call returns to main.
      const later = current.locator("xpath=following-sibling::li[button][3]");
      const address = (await later.locator("span").nth(1).textContent()) ?? "";
      expect(address).toMatch(/^0x/u);
      await later.getByRole("button", { name: `Breakpoint at ${address}` }).click();
      await tab(page, "Breakpoints");
      const list = page.getByRole("list", { name: "Breakpoints" });
      await expect(list).toContainText(address);

      await button(page, "Continue").click();
      await expect(current.locator("span").nth(1)).toHaveText(address);

      await list.getByRole("button", { name: `Delete ${address}` }).click();
      await expect(list).not.toContainText(address);
      await list.getByRole("button", { name: "Delete main" }).click();
      await expect(list.getByRole("listitem")).toHaveCount(0);
      await button(page, "Continue").click();
      await expect(status(page)).toContainText("Program ended");
    } finally {
      await app.stop();
    }
  });

  test("a watchpoint stops where its value is written", async ({ page }) => {
    const app = await localApp([fixture("watch-gcc-o0")]);
    try {
      await page.goto(app.control);
      await tab(page, "Breakpoints");
      await page.getByRole("textbox", { name: "Function to break in" }).fill("main");
      await page.getByRole("textbox", { name: "Function to break in" }).press("Enter");
      await button(page, "Start").click();
      await tab(page, "Call Stack");
      await expect(stack(page).getByRole("button").first()).toContainText("main");

      await tab(page, "Breakpoints");
      await page.getByRole("textbox", { name: "Expression to watch" }).fill("watch_i32");
      await page.getByRole("button", { name: "Watch", exact: true }).click();
      const list = page.getByRole("list", { name: "Breakpoints" });
      await expect(list).toContainText("watch_i32");
      await expect(list).not.toContainText("not bound yet");

      await button(page, "Continue").click();
      await tab(page, "Call Stack");
      await expect(stack(page).getByRole("button").first()).toContainText("scalar_stores");
      await showPane(page, "Stops");
      await expect(
        page.getByRole("list", { name: "Stop history" }).getByRole("listitem").first(),
      ).toContainText("Watchpoint");
      await tab(page, "Breakpoints");
      await expect(list).toContainText("hit 1×");

      await list.getByRole("button", { name: "Delete watch watch_i32" }).click();
      await expect(list).not.toContainText("watch_i32");
    } finally {
      await app.stop();
    }
  });

  test("picking a caller's frame shows its line and its values", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await page.goto(app.control);
      await tab(page, "Breakpoints");
      await page.getByRole("textbox", { name: "Function to break in" }).fill("breakpoint_target");
      await page.getByRole("textbox", { name: "Function to break in" }).press("Enter");
      await button(page, "Start").click();
      await expect(pcLine(page)).toContainText("return microscope_value;");

      await tab(page, "Call Stack");
      await stack(page).getByRole("button").nth(1).click();
      await expect(stack(page).getByRole("button").nth(1)).toHaveAttribute("aria-current", "true");
      await expect(pcLine(page)).toContainText("uint64_t first = breakpoint_target();");
      await expect(page).toHaveURL(/[?&]line=10(&|$)/u);
      await page.getByRole("tab", { name: "Variables", exact: true }).click();
      await expect(page.getByRole("group", { name: "Variables" })).toContainText("second");

      // Shift+F11 steps out of the call, back to the line in main.
      await stack(page).getByRole("button").first().click();
      await page.keyboard.press("Shift+F11");
      await expect(stack(page).getByRole("button").first()).toContainText("main at basic.c:10");
    } finally {
      await app.stop();
    }
  });

  test("a shared link opens the same file and line, and breakpoints survive a reload", async ({
    page,
    browser,
  }) => {
    // Viewers read only sources under the directory microscope web started in.
    const app = await localApp([fixture("basic")], { cwd: built });
    try {
      await openBasic(page, app.control);
      await clickGutter(page, 6);
      await expect(page.locator(".ms-bp-bound")).toHaveCount(1);

      await page.reload();
      await expect(page.getByRole("tab", { name: "basic.c" })).toBeVisible();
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
      await other.close();
    } finally {
      await app.stop();
    }
  });

  test("a click in the source keeps the view where it is", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await page.goto(app.control);
      await expect(status(page)).toContainText("Program loaded, not started");
      const link = new URL(`${app.origin}/app/debug/s/local`);
      link.searchParams.set("src", path.join(root, "tests", "fixtures", "c", "returns.c"));
      link.searchParams.set("line", "1");
      await page.goto(link.toString());
      const scroller = page.locator(".cm-scroller:visible");
      await expect(page.locator(".cm-line:visible").first()).toBeVisible();
      expect(await scroller.evaluate((node) => node.scrollTop)).toBe(0);

      // The last line in view: centering it would scroll.
      const line = await scroller.evaluate((node) => {
        const bottom = node.getBoundingClientRect().bottom;
        const lines = [...node.querySelectorAll(".cm-line")];
        return lines.filter((each) => each.getBoundingClientRect().bottom < bottom).length;
      });
      expect(line).toBeGreaterThan(3);
      await page
        .locator(".cm-line:visible")
        .nth(line - 1)
        .click();
      await expect(page).toHaveURL(new RegExp(`[?&]line=${line}(&|$)`, "u"));
      // Two frames: CodeMirror scrolls in the frame after a change.
      await page.evaluate(
        () =>
          new Promise((done) => {
            requestAnimationFrame(() => requestAnimationFrame(done));
          }),
      );
      expect(await scroller.evaluate((node) => node.scrollTop)).toBe(0);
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
      await expect(
        page.getByRole("tabpanel", { name: "missing.c" }).getByRole("alert"),
      ).toContainText("does not exist");
    } finally {
      await app.stop();
    }
  });
});

async function quick(page: Page, query: string, side = false) {
  await page.keyboard.press("Control+p");
  const input = page.getByRole("combobox", { name: "Open file" });
  await input.fill(query);
  await expect(page.getByRole("listbox").getByRole("option").first()).toBeVisible();
  await input.press(side ? "Control+Enter" : "Enter");
  await expect(input).toHaveCount(0);
}

test("a deep link, Quick Open and execution each put F9 on the right line", async ({ page }) => {
  const app = await localApp([fixture("basic")]);
  try {
    const url = new URL(app.control);
    url.searchParams.set("src", basicSource);
    url.searchParams.set("line", "10");
    await page.goto(url.toString());
    await expect(page.locator(".ms-target")).toContainText("uint64_t first");
    await page.locator(".cm-content").focus();
    await page.keyboard.press("F9");
    await expect(page.locator(".ms-bp-bound")).toHaveCount(1);
    await button(page, "Start").click();
    await expect(pcLine(page)).toContainText("uint64_t first");
    await quick(page, ":12");
    await expect(page.locator(".cm-content")).toBeFocused();
    await page.keyboard.press("F9");
    await expect(page.locator(".ms-bp-bound")).toHaveCount(2);
    await expect(page.locator(".ms-target")).toContainText("return first");
    await expect(pcLine(page)).toContainText("uint64_t first");
    await page.getByRole("button", { name: /Paused at basic\.c:10/u }).click();
    await expect(page.locator(".ms-target")).toHaveCount(0);
    await button(page, "Continue").click();
    await expect(pcLine(page)).toContainText("return first");
  } finally {
    await app.stop();
  }
});

test("independent split cursors, history, preview cancellation and reload", async ({ page }) => {
  const app = await localApp([fixture("basic")]);
  try {
    await openBasic(page, app.control);
    await quick(page, ":10");
    await page.getByRole("tab", { name: /basic\.c/u }).click({ button: "right" });
    await page.getByRole("menuitem", { name: "Split Right" }).click();
    const editors = page.locator("[data-source]:visible");
    await expect(editors).toHaveCount(2);
    await quick(page, ":12");
    const markers = page.locator(".ms-target:visible");
    await expect(markers).toHaveText([/uint64_t first/u, /return first/u]);
    await page.keyboard.press("Control+p");
    const input = page.getByRole("combobox", { name: "Open file" });
    await input.fill(":6");
    await input.press("ArrowDown");
    await expect(markers.last()).toContainText("return microscope_value");
    await expect(page).toHaveURL(/[?&]line=12/u);
    await input.press("Escape");
    await expect(editors.last().locator(".cm-content")).toBeFocused();
    await page.keyboard.press("F9");
    await expect(page.locator(".ms-bp-bound")).toHaveCount(2);
    await editors.first().locator(".cm-content").focus();
    await page.keyboard.press("F9");
    await expect(page.locator(".ms-bp-bound")).toHaveCount(4);
    await tab(page, "Breakpoints");
    const list = page.getByRole("list", { name: "Breakpoints" });
    await expect(list).toContainText("basic.c:10");
    await expect(list).toContainText("basic.c:12");
    await page.reload();
    await expect(markers).toHaveText([/uint64_t first/u, /return first/u]);
    await page
      .getByRole("tab", { name: /basic\.c/u })
      .last()
      .click({ button: "middle" });
    await expect(editors).toHaveCount(1);
    await expect(page.locator(".ms-bp-bound")).toHaveCount(2);
    await quick(page, ":6");
    await page.getByRole("button", { name: "Back", exact: true }).click();
    await expect(markers).toHaveText(/uint64_t first/u);
    await page.getByRole("button", { name: "Forward", exact: true }).click();
    await expect(markers).toHaveText(/return microscope_value/u);
  } finally {
    await app.stop();
  }
});

test("a project file can be found before launch, rearranged, searched, and reopened", async ({
  page,
}) => {
  const app = await localApp([fixture("basic")]);
  try {
    await openBasic(page, app.control);
    await quick(page, "line-sliding.c:6");
    const first = page.getByRole("tab", { name: /basic\.c/u });
    const moved = page.getByRole("tab", { name: /line-sliding\.c/u });
    await expect(moved).toHaveAttribute("aria-selected", "true");
    await moved.dragTo(first, { targetPosition: { x: 3, y: 10 } });
    const strip = page.getByRole("tablist").first();
    await expect(strip.getByRole("tab").first()).toHaveText(/line-sliding\.c/u);
    await moved.click({ button: "middle" });
    await page.getByRole("button", { name: "Files", exact: true }).click();
    const side = page.getByRole("complementary", { name: "Source navigation" });
    await side.getByRole("searchbox", { name: "Filter files" }).fill("line-sliding.c");
    await side.getByRole("button", { name: "line-sliding.c", exact: true }).click();
    await expect(moved).toBeVisible();
    await page.keyboard.press("Control+Shift+f");
    const input = side.getByRole("searchbox", { name: "Search text" });
    await input.fill("uint64_t second = breakpoint_target();");
    await input.press("Enter");
    const match = side.getByRole("button", { name: /^11 .*uint64_t second/u }).first();
    await expect(match).toBeVisible();
    await input.press("ArrowDown");
    await expect(page.locator(".ms-target:visible")).toContainText("uint64_t second");
    await expect(page).toHaveURL(/line-sliding\.c/u);
    await page.keyboard.press("Escape");
    await expect(page.locator(".ms-target:visible")).toHaveCount(0);
    await match.click();
    await expect(page.locator(".ms-target:visible")).toContainText("uint64_t second");
    await expect(input).toHaveValue("uint64_t second = breakpoint_target();");
    await side.getByRole("button", { name: "Close sidebar" }).click();
    await page.locator(".cm-content:visible").focus();
    await page.keyboard.press("Control+f");
    const find = page.getByRole("textbox", { name: "Find in file" });
    await find.fill("uint64_t first");
    await find.press("Enter");
    await expect(page).toHaveURL(/[?&]line=10/u);
    await find.press("Escape");
    await quick(page, "@breakpoint_target");
    await expect(page.locator(".ms-target:visible")).toContainText("breakpoint_target(void)");
  } finally {
    await app.stop();
  }
});

test("Locate source repairs a trimmed build path live before Start", async ({ page }) => {
  const app = await localApp([fixture("server-go-trimpath")]);
  const local = path.join(root, "tests", "fixtures", "go", "server", "main.go");
  try {
    await page.goto(app.control);
    await expect(status(page)).toContainText("Program loaded");
    await quick(page, "microscope.test/server/main.go:24");
    const locate = page.getByRole("button", { name: "Locate source…" });
    await expect(locate).toBeVisible();
    page.on("dialog", (dialog) => dialog.accept(dialog.type() === "prompt" ? local : ""));
    await locate.click();
    await expect(page.locator(".ms-target")).toContainText("net.Listen");
    await page.keyboard.press("F9");
    await expect(page.locator(".ms-bp-bound")).toHaveCount(1);
    await button(page, "Start").click();
    // Launching the unoptimized Go runtime can take several seconds under load.
    await expect(pcLine(page)).toContainText("net.Listen", { timeout: 12_000 });
    await expect(page.locator("[data-source]:visible")).toHaveAttribute("data-source", local);
    await button(page, "Stop").click();
  } finally {
    await app.stop();
  }
});

test("a file with the same name outside the build stays unbound", async ({ page }, info) => {
  const elsewhere = info.outputPath("separate", "basic.c");
  mkdirSync(path.dirname(elsewhere), { recursive: true });
  copyFileSync(basicSource, elsewhere);
  const app = await localApp([fixture("basic")]);
  try {
    const url = new URL(app.control);
    url.searchParams.set("src", elsewhere);
    url.searchParams.set("line", "10");
    await page.goto(url.toString());
    await expect(page.locator(".ms-target")).toContainText("uint64_t first");
    await page.locator(".cm-content").focus();
    await page.keyboard.press("F9");
    await expect(page.locator(".ms-bp-pending")).toHaveCount(1);
    await button(page, "Start").click();
    await expect(status(page)).toContainText("Program ended");
    await expect(page.locator(".ms-bp-bound")).toHaveCount(0);
  } finally {
    await app.stop();
  }
});

test("a viewer cannot discover sources beyond the shared directory", async ({ page }) => {
  const app = await localApp([fixture("basic")], {
    cwd: path.join(root, "tests", "fixtures", "go"),
  });
  try {
    await page.goto(app.view);
    await expect(status(page)).toContainText("Program loaded, not started");
    await page.keyboard.press("Control+p");
    await page.getByRole("combobox", { name: "Open file" }).fill("basic.c");
    await expect(page.getByRole("dialog", { name: "Quick Open" })).toContainText("No matches");
    const code = await page.evaluate(
      async (file) =>
        (
          await fetch("/api/navigation", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ action: "discover", paths: [file] }),
          })
        ).status,
      basicSource,
    );
    expect(code).toBe(403);
  } finally {
    await app.stop();
  }
});

test("leaving a file while a definition is pending cancels the jump", async ({ page }) => {
  const app = await localApp([fixture("basic")]);
  let release = () => {};
  const held = new Promise<void>((done) => {
    release = done;
  });
  const waiting = page.waitForRequest(
    (req) => req.url().endsWith("/api/navigation") && req.postDataJSON().action === "resolve",
  );
  try {
    await page.route("**/api/navigation", async (route) => {
      if (route.request().postDataJSON().action !== "resolve") return route.continue();
      await held;
      return route.fulfill({ json: { server: "test", hits: [{ path: basicSource, line: 5 }] } });
    });
    await openBasic(page, app.control);
    await quick(page, ":6");
    await page.keyboard.press("End");
    await page.keyboard.press("ArrowLeft");
    await page.keyboard.press("ArrowLeft");
    await page.keyboard.press("F12");
    await waiting;
    await quick(page, "line-sliding.c:6");
    const reply = page.waitForResponse(
      (res) =>
        res.url().endsWith("/api/navigation") && res.request().postDataJSON().action === "resolve",
    );
    release();
    await (await reply).finished();
    await expect(page.getByRole("tab", { name: "line-sliding.c" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page).toHaveURL(/line-sliding\.c/u);
  } finally {
    release();
    await app.stop();
  }
});

test("missing tools offer possible definitions and text search without claiming references", async ({
  page,
}) => {
  const app = await localApp([fixture("basic")], { env: { PATH: "" } });
  try {
    await openBasic(page, app.control);
    await quick(page, ":10");
    await page.keyboard.press("End");
    for (let i = 0; i < 5; i += 1) await page.keyboard.press("ArrowLeft");
    await page.keyboard.press("F12");
    const panel = page.getByRole("complementary", { name: "Source navigation" });
    await expect(panel).toContainText("Possible definitions of breakpoint_target");
    await expect(panel).toContainText("clangd is unavailable on PATH");
    await expect(
      panel.getByRole("button", { name: /^5 .*breakpoint_target/u }).first(),
    ).toBeVisible();
    await page.keyboard.press("Shift+F12");
    await expect(panel).toContainText("Search for “breakpoint_target”");
    await panel.getByRole("button", { name: "Search for “breakpoint_target”" }).click();
    await expect(panel).toContainText("Text matches");
    await expect(
      panel.getByRole("button", { name: /^10 .*breakpoint_target/u }).first(),
    ).toBeVisible();
  } finally {
    await app.stop();
  }
});

test("a stop during Quick Open preserves the preview and offers a return to execution", async ({
  page,
}) => {
  const app = await localApp([fixture("basic")]);
  try {
    await openBasic(page, app.control);
    await quick(page, ":10");
    await page.keyboard.press("F9");
    await expect(page.locator(".ms-bp-bound")).toHaveCount(1);
    await quick(page, ":12");
    await page.keyboard.press("Control+p");
    const input = page.getByRole("combobox", { name: "Open file" });
    await input.fill(":6");
    await input.press("ArrowDown");
    await expect(page.locator(".ms-target:visible")).toContainText("return microscope_value");
    await input.press("F5");
    const stopped = page.getByRole("button", { name: /Paused at basic\.c:10/u });
    await expect(stopped).toBeVisible();
    await expect(input).toBeFocused();
    await expect(input).toHaveValue(":6");
    await input.press("Escape");
    await expect(page.locator(".ms-target:visible")).toContainText("return first");
    await stopped.click();
    await expect(pcLine(page)).toContainText("uint64_t first");
    await expect(page.locator(".ms-target")).toHaveCount(0);
    await button(page, "Continue").click();
    await expect(status(page)).toContainText("Program ended");
    await expect(page.locator(".ms-pc, .ms-target")).toHaveCount(0);
  } finally {
    await app.stop();
  }
});

test("a preview gutter commits its file and closing every view keeps the breakpoint", async ({
  page,
}) => {
  const app = await localApp([fixture("basic")]);
  try {
    await openBasic(page, app.control);
    await quick(page, "line-sliding.c:6");
    await page.getByRole("tab", { name: "basic.c" }).click({ button: "middle" });
    await page.keyboard.press("Control+p");
    const input = page.getByRole("combobox", { name: "Open file" });
    await input.fill("basic.c:10");
    await input.press("ArrowDown");
    // A fuzzy query may have several matches. Move back to the exact match.
    await input.press("ArrowUp");
    const line = page.locator(".cm-line.ms-target:visible");
    await expect(line).toContainText("uint64_t first");
    const box = await line.boundingBox();
    const gutter = await page.locator(".ms-bp-gutter:visible").boundingBox();
    if (!box || !gutter) throw new Error("No preview gutter");
    await page.mouse.click(gutter.x + gutter.width / 2, box.y + box.height / 2);
    await expect(input).toHaveCount(0);
    await expect(page.getByRole("tab", { name: "basic.c" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page.locator(".ms-bp-bound:visible")).toHaveCount(1);
    for (const name of ["basic.c", "line-sliding.c"]) {
      await page.getByRole("tab", { name }).click({ button: "middle" });
    }
    await expect(page.locator("[data-source]:visible")).toHaveCount(0);
    await quick(page, "basic.c:10");
    await expect(line).toContainText("uint64_t first");
    await expect(page.locator(".ms-bp-bound:visible")).toHaveCount(1);
    await button(page, "Start").click();
    await expect(pcLine(page)).toContainText("uint64_t first");
  } finally {
    await app.stop();
  }
});

test("dragging from Files to a split leaves the caller visible", async ({ page }) => {
  const app = await localApp([fixture("basic")]);
  try {
    await openBasic(page, app.control);
    await quick(page, ":10");
    await page.getByRole("button", { name: "Files", exact: true }).click();
    await page.getByRole("searchbox", { name: "Filter files" }).fill("line-sliding.c");
    const tabPanel = page.getByRole("tabpanel", { name: "basic.c" });
    const box = await tabPanel.boundingBox();
    if (!box) throw new Error("No source pane");
    await page.getByRole("button", { name: "line-sliding.c", exact: true }).dragTo(tabPanel, {
      targetPosition: { x: box.width - 4, y: box.height / 2 },
    });
    await expect(page.locator("[data-source]:visible")).toHaveCount(2);
    await expect(tabPanel.locator(".ms-target")).toContainText("uint64_t first");
    await expect(page.getByRole("tabpanel", { name: "line-sliding.c" })).toBeVisible();
  } finally {
    await app.stop();
  }
});
