import * as path from "node:path";

import type { Page } from "@playwright/test";

import { expect, localApp, pieSymbolAddress, root, showPane, test } from "./support";

const fixture = (name: string) => path.join(root, "build", "test-programs", name);
const records = fixture("records-c-gcc-o0");
/** `global_record`; fixed, since the debugger turns off address randomization. */
const RECORD = pieSymbolAddress(records, "global_record");
/** Where records' executable is mapped; the page below it is not. */
const IMAGE = "0x555555554000";

const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
const button = (page: Page, name: string) =>
  toolbar(page).getByRole("button", { name, exact: true });
const status = (page: Page) => page.locator("main output").first();
const stack = (page: Page) => page.getByRole("list", { name: "Call stack" });
const stops = (page: Page) =>
  page.getByRole("list", { name: "Stop history" }).getByRole("listitem");
const variables = (page: Page) => page.getByRole("group", { name: "Variables" });
const log = (page: Page) => page.getByRole("log", { name: "Console output" });
const consoleInput = (page: Page) => page.getByRole("combobox", { name: "Console input" });
const tab = (page: Page, name: string) => page.getByRole("tab", { name, exact: true }).click();

/** Stops at the first call of a function, with nothing else changed. */
async function stopIn(page: Page, link: string, fn: string) {
  await page.goto(link);
  await tab(page, "Breakpoints");
  const box = page.getByRole("textbox", { name: "Function to break in" });
  await box.fill(fn);
  await box.press("Enter");
  await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText(`${fn}()`);
  await button(page, "Start").click();
  await tab(page, "Call Stack");
  await expect(stack(page).getByRole("button").first()).toContainText(fn);
}

/** Runs a console line and waits for its answer: everything the page heard before it is handled. */
async function fence(page: Page, line: string) {
  await tab(page, "Console");
  const before = await log(page).locator("[data-entry]").count();
  await consoleInput(page).fill(line);
  await consoleInput(page).press("Enter");
  await expect(log(page).locator("[data-entry]")).toHaveCount(before + 1);
  await expect(log(page).locator("[data-entry]").last()).not.toContainText("…");
}

interface Wire {
  /** Keeps answers to a command from the page until `release`. */
  hold(command: string): void;
  release(): void;
  /** Changes every later answer to a command. */
  rewrite(command: string, change: (answer: Record<string, unknown>) => unknown): void;
}

/** Sits between the page and microscope web, the way a slow or odd server would. */
async function wire(page: Page): Promise<Wire> {
  const commands = new Map<number, string>();
  const rewrites = new Map<string, (answer: Record<string, unknown>) => unknown>();
  const held: (string | Buffer)[] = [];
  let holding: string | null = null;
  let toPage: (message: string | Buffer) => void = () => {};
  await page.routeWebSocket(/\/api\/ws$/u, (socket) => {
    commands.clear();
    const server = socket.connectToServer();
    toPage = (message) => socket.send(message);
    socket.onMessage((message) => {
      if (typeof message === "string") {
        const sent = JSON.parse(message) as { type: string; id: number; command: string };
        if (sent.type === "request") {
          commands.set(sent.id, sent.command);
        }
      }
      server.send(message);
    });
    server.onMessage((message) => {
      if (typeof message !== "string") {
        // A binary frame starts with the id of the request it answers.
        if (holding !== null && commands.get(message.readUInt32LE(0)) === holding) {
          held.push(message);
        } else {
          socket.send(message);
        }
        return;
      }
      const answer = JSON.parse(message) as Record<string, unknown>;
      const command = answer.type === "response" ? commands.get(Number(answer.id)) : undefined;
      if (command !== undefined && command === holding) {
        held.push(message);
        return;
      }
      const change = command === undefined ? undefined : rewrites.get(command);
      socket.send(change ? JSON.stringify(change(answer)) : message);
    });
  });
  return {
    hold: (command) => {
      holding = command;
    },
    release: () => {
      holding = null;
      for (const message of held.splice(0)) {
        toPage(message);
      }
    },
    rewrite: (command, change) => {
      rewrites.set(command, change);
    },
  };
}

test.describe("debugger panes", () => {
  test("a list longer than one read pages past the first 1024", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopIn(page, app.control, "inspect_records");
      await tab(page, "Variables");
      await variables(page).getByRole("button", { name: "Open large", exact: true }).click();
      await variables(page).getByRole("button", { name: "Open padding", exact: true }).click();
      // Not by role or text: both search a thousand rows, which is slow in Firefox.
      const more = variables(page).locator("button", { hasText: /^Show 100 more of 2,048/u });
      const row = (name: string) => variables(page).locator(`[title$="${name}"]`);
      for (let shown = 100; shown <= 1000; shown += 100) {
        await expect(row(`[${shown - 1}]`)).toBeVisible();
        await more.click();
      }
      await expect(row("[1023]")).toBeVisible();
      await more.click();
      // Past what the debugger answers in one read.
      await expect(row("[1199]")).toBeVisible();
    } finally {
      await app.stop();
    }
  });

  test("memory at the start of a mapping reads it, not unreadable bytes", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopIn(page, app.control, "inspect_records");
      await showPane(page, "Memory");
      const at = page.getByRole("textbox", { name: "Address or expression" });
      // The view starts 32 KiB earlier, in pages nothing maps; reads stop at the first of them.
      await at.fill("0x555555554010");
      await at.press("Enter");
      await expect(page.locator(`[data-address='${IMAGE}']`)).toContainText("7f454c46");
    } finally {
      await app.stop();
    }
  });

  test("the keyboard moves through memory and keeps the byte on screen", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopIn(page, app.control, "inspect_records");
      await showPane(page, "Memory");
      const at = page.getByRole("textbox", { name: "Address or expression" });
      await at.fill(RECORD);
      await at.press("Enter");
      await page.locator(`#mem-${RECORD.slice(2)}`).click();
      for (let row = 0; row < 40; row++) {
        await page.keyboard.press("ArrowDown");
      }
      const grid = page.getByRole("grid", { name: "Memory" });
      const selected = (BigInt(RECORD) + 40n * 16n).toString(16);
      await expect(grid).toHaveAttribute("aria-activedescendant", `mem-${selected}`);
      await expect(page.locator(`#mem-${selected}`)).toBeInViewport();
    } finally {
      await app.stop();
    }
  });

  test("an unchanged watch keeps its full value across stops", async ({ page }) => {
    const app = await localApp([fixture("basic")]);
    try {
      await stopIn(page, app.control, "main");
      await tab(page, "Watch");
      const add = page.getByRole("textbox", { name: "Watch expression" });
      await add.fill("microscope_value");
      await add.press("Enter");
      const watch = page.getByRole("group", { name: "Watch" });
      const value = "1234605616436508552";
      await expect(watch.locator("li").first()).toContainText("uint64_t");
      await expect(watch).toContainText(value);

      await showPane(page, "Stops");
      await page.keyboard.press("F10");
      await expect(stops(page)).toHaveCount(2);
      await page.keyboard.press("F10");
      await expect(stops(page)).toHaveCount(3);
      await tab(page, "Watch");
      await expect(watch).toContainText(value);
      await expect(watch).not.toContainText("Plot");
      await expect(watch.locator("svg")).toHaveCount(0);
      await expect(watch.locator("[title^='was']")).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });

  test("a console result keeps what it showed after the program moves on", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopIn(page, app.control, "inspect_records");
      await tab(page, "Console");
      await consoleInput(page).fill("*record");
      await consoleInput(page).press("Enter");
      await log(page).getByRole("button", { name: "Open *record", exact: true }).click();
      await log(page).getByRole("button", { name: "Open inner", exact: true }).click();
      await expect(log(page)).toContainText("signed_value");
      await expect(log(page)).not.toContainText("Plot");

      await toolbar(page).getByRole("button", { name: "Step over", exact: true }).click();
      await showPane(page, "Stops");
      await expect(stops(page)).toHaveCount(2);
      await fence(page, "1");
      await expect(log(page)).toContainText("signed_value");
      await expect(log(page)).not.toContainText("stale");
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
      const scroller = page.locator(".cm-scroller");
      await expect(page.locator(".cm-line").first()).toBeVisible();
      expect(await scroller.evaluate((node) => node.scrollTop)).toBe(0);

      // The last line in view: centering it would scroll.
      const line = await scroller.evaluate((node) => {
        const bottom = node.getBoundingClientRect().bottom;
        const lines = [...node.querySelectorAll(".cm-line")];
        return lines.filter((each) => each.getBoundingClientRect().bottom < bottom).length;
      });
      expect(line).toBeGreaterThan(3);
      await page
        .locator(".cm-line")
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

  test("a change to a value leaves the source the person picked", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopIn(page, app.control, "inspect_records");
      const other = path.join(root, "tests", "fixtures", "c", "basic.c");
      const link = new URL(page.url());
      link.searchParams.set("src", other);
      link.searchParams.set("line", "3");
      await page.goto(link.toString());
      await expect(page.locator(".cm-line.ms-target")).toContainText("microscope_value");

      await tab(page, "Variables");
      await variables(page).getByRole("button", { name: "Open record", exact: true }).click();
      await variables(page).getByRole("button", { name: "Open inner", exact: true }).click();
      await variables(page)
        .getByRole("button", { name: /^signed_value = -7\./u })
        .dblclick();
      await page.getByRole("textbox", { name: "New value of signed_value" }).press("Escape");
      // Focus comes back to the value, not to the page.
      await expect(
        variables(page).getByRole("button", { name: /^signed_value = -7\./u }),
      ).toBeFocused();

      await page.keyboard.press("Enter");
      const box = page.getByRole("textbox", { name: "New value of signed_value" });
      await box.fill("-9");
      await box.press("Enter");
      const changed = variables(page).getByRole("button", { name: /^signed_value = -9\./u });
      await expect(changed).toBeVisible();
      await expect(changed).toBeFocused();
      // Every pane reads values again; the source stays on the picked file.
      expect(new URL(page.url()).searchParams.get("src")).toBe(other);
    } finally {
      await app.stop();
    }
  });

  test("completions are dropped once the line changes, and close when the field is left", async ({
    page,
  }) => {
    const app = await localApp([records]);
    try {
      const slow = await wire(page);
      await stopIn(page, app.control, "inspect_records");
      await tab(page, "Console");
      const input = consoleInput(page);
      const list = page.getByRole("listbox", { name: "Completions" });

      slow.hold("completions");
      await input.fill("*rec");
      await input.press("Tab");
      await input.fill("*record->inner");
      const top = stack(page).getByRole("button").first();
      const before = await top.textContent();
      slow.release();
      // A step's events come after the late answer, so once the stack moves, the answer has
      // been handled. F10 works from the field and leaves focus in it.
      await page.keyboard.press("F10");
      await expect(top).not.toHaveText(before ?? "");
      await expect(input).toBeFocused();
      await expect(list).toBeHidden();
      await expect(input).toHaveValue("*record->inner");

      await input.fill("*rec");
      await input.press("Tab");
      await expect(list).toBeVisible();
      await expect(input).toHaveAttribute("aria-controls", /.+/u);
      await log(page).click();
      await expect(list).toBeHidden();
      await expect(input).not.toHaveAttribute("aria-controls");
    } finally {
      await app.stop();
    }
  });

  test("memory goes to the latest place asked for", async ({ page }) => {
    const app = await localApp([records]);
    try {
      const slow = await wire(page);
      await stopIn(page, app.control, "inspect_records");
      await showPane(page, "Memory");
      const at = page.getByRole("textbox", { name: "Address or expression" });
      slow.hold("evaluate");
      await at.fill("record");
      await at.press("Enter");
      await at.fill("0x10");
      await at.press("Enter");
      await expect(page.locator("[data-address='0x10']")).toBeVisible();
      slow.release();
      await fence(page, "1");
      await tab(page, "Memory");
      await expect(page.locator("[data-address='0x10']")).toBeVisible();
      await expect(page.locator(`[data-address='${RECORD}']`)).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });

  test("a frame with no machine code says so, and old listings are let go", async ({ page }) => {
    // Interpreted and awaited frames come without a program counter.
    await page.addInitScript(() => {
      const watched = new Set<Element>();
      const { observe, unobserve } = IntersectionObserver.prototype;
      IntersectionObserver.prototype.observe = function (target) {
        watched.add(target);
        observe.call(this, target);
      };
      IntersectionObserver.prototype.unobserve = function (target) {
        watched.delete(target);
        unobserve.call(this, target);
      };
      (window as unknown as { watched: Set<Element> }).watched = watched;
    });
    const app = await localApp([fixture("basic")]);
    try {
      const odd = await wire(page);
      await stopIn(page, app.control, "main");
      await showPane(page, "Disassembly");
      const listing = page.getByRole("list", { name: "Instructions" });
      await expect(listing).toBeVisible();
      for (const line of [11, 12]) {
        await page.keyboard.press("F10");
        await expect(stack(page).getByRole("button").first()).toContainText(`:${line}`);
        await expect(listing.locator("[aria-current='true']")).toBeVisible();
      }
      // A new list at every stop, and only the one on the page is watched.
      const watching = await page.evaluate(
        () =>
          [...(window as unknown as { watched: Set<Element> }).watched].filter(
            (each) => each.getAttribute("aria-label") === "Instructions",
          ).length,
      );
      expect(watching).toBe(1);

      odd.rewrite("stackTrace", (answer) => {
        const body = answer.body as { stackFrames: Record<string, unknown>[] };
        for (const frame of body.stackFrames) {
          delete frame.instructionPointerReference;
        }
        return answer;
      });
      await page.keyboard.press("F10");
      await expect(stack(page).getByRole("button").first()).toContainText(":13");
      await expect(page.getByRole("tabpanel", { name: "Disassembly" })).toContainText(
        "No instructions to show for this frame.",
      );
    } finally {
      await app.stop();
    }
  });

  test("a module list that fails says why, once, and clears when the session ends", async ({
    page,
  }) => {
    const app = await localApp([fixture("basic")]);
    try {
      const odd = await wire(page);
      odd.rewrite("modules", (answer) => ({
        type: "response",
        id: answer.id,
        command: "modules",
        success: false,
        error: "failed",
        message: "the module list broke",
      }));
      await page.goto(app.control);
      await showPane(page, "Modules");
      const pane = page.getByRole("tabpanel", { name: "Modules" });
      await expect(pane.getByRole("alert")).toContainText("the module list broke");
      await expect(pane).not.toContainText("Modules show once");

      await button(page, "Stop").click();
      await expect(status(page)).toContainText("No program loaded");
      await expect(pane.getByRole("alert")).toHaveCount(0);
      await expect(pane).toContainText("Modules show once");
    } finally {
      await app.stop();
    }
  });

  test("a value being changed closes once the program runs", async ({ page }) => {
    const app = await localApp([records]);
    try {
      await stopIn(page, app.control, "inspect_records");
      await tab(page, "Watch");
      const add = page.getByRole("textbox", { name: "Watch expression" });
      await add.fill("record->inner.signed_value");
      await add.press("Enter");
      const watch = page.getByRole("group", { name: "Watch" });
      await watch.getByRole("button", { name: /^record->inner\.signed_value = -7\./u }).dblclick();
      const box = page.getByRole("textbox", { name: "New value of record->inner.signed_value" });
      await expect(box).toBeFocused();

      // F5 works from the field, and a running program has no value to change.
      await page.keyboard.press("F5");
      await expect(status(page)).toContainText("Program ended");
      await expect(box).toHaveCount(0);
    } finally {
      await app.stop();
    }
  });

  test("a failed refresh of the process list shows over the old list", async ({ page, local }) => {
    // The first listing hangs; a refresh drops it rather than let it land late.
    let first = true;
    await page.route("**/api/processes", async (route) => {
      if (first) {
        first = false;
        return;
      }
      await route.continue();
    });
    await page.goto(local.control);
    await page.getByRole("tab", { name: "Attach to a process" }).click();
    const dropped = page.waitForEvent("requestfailed", (request) =>
      request.url().endsWith("/api/processes"),
    );
    await page.getByRole("button", { name: "Refresh", exact: true }).click();
    await dropped;
    await expect(page.getByRole("list", { name: "Processes" })).toBeVisible();

    await page.unrouteAll({ behavior: "ignoreErrors" });
    await page.route("**/api/processes", (route) =>
      route.fulfill({ status: 500, contentType: "text/plain", body: "ps broke" }),
    );
    await page.getByRole("button", { name: "Refresh", exact: true }).click();
    await expect(page.getByText("Could not list processes")).toBeVisible();
    await expect(page.getByRole("list", { name: "Processes" })).toBeVisible();
  });
});
