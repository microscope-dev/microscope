import { createSignal, flush } from "solid-js";
import { describe, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { applyPrefs, setPrefs } from "../src/prefs";
import { Button } from "../src/ui/Button";
import { CommandPalette } from "../src/ui/CommandPalette";
import { type Command, commandIndex } from "../src/ui/commands";
import { Dialog } from "../src/ui/Dialog";
import { FilterChip } from "../src/ui/FilterChip";
import { Menu, type MenuEntry, MenuGroup } from "../src/ui/Menu";
import { Popover } from "../src/ui/Popover";
import { EmptyState, ErrorState, LoadingState } from "../src/ui/States";
import { Tabs } from "../src/ui/Tabs";
import { toast, ToastRegion } from "../src/ui/Toast";
import { expectBudget, measure, PERF } from "./perf";
import { act, cleanup, expectAccessible, render, settleTransitions } from "./render";

const focused = () => document.activeElement;

const press = async (keys: string) => {
  await userEvent.keyboard(keys);
  flush();
};

function entries(log: string[], prefix: string): MenuEntry[] {
  return [
    { kind: "item", id: "a", label: `${prefix} Alpha`, run: () => log.push(`${prefix}-alpha`) },
    { kind: "separator", id: "s" },
    { kind: "item", id: "b", label: `${prefix} Beta`, disabled: true, run: () => log.push("bad") },
    { kind: "item", id: "c", label: `${prefix} Gamma`, run: () => log.push(`${prefix}-gamma`) },
  ];
}

describe("Menu", () => {
  test("opens from the keyboard, skips nothing but separators, and runs the chosen item", async () => {
    const log: string[] = [];
    render(() => <Menu label="File" items={entries(log, "File")} />);
    const trigger = page.getByRole("button", { name: "File" }).element() as HTMLElement;
    trigger.focus();

    await press("{ArrowDown}");
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    expect(focused()?.textContent).toContain("File Alpha");

    await press("{ArrowDown}");
    expect(focused()?.textContent).toContain("File Beta");
    await press("{Enter}");
    // Disabled items do nothing and keep the menu open.
    expect(log).toEqual([]);

    await press("{ArrowDown}{ArrowDown}");
    // Wraps from the last item to the first.
    expect(focused()?.textContent).toContain("File Alpha");
    await press("{End}");
    expect(focused()?.textContent).toContain("File Gamma");
    await press("{Enter}");
    expect(log).toEqual(["File-gamma"]);
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(focused()).toBe(trigger);
  });

  test("type-ahead finds checked radio items by their label", async () => {
    render(() => (
      <Menu
        label="Theme"
        items={[
          { kind: "radio", id: "light", label: "Light", checked: false, run: () => {} },
          { kind: "radio", id: "dark", label: "Dark", checked: true, run: () => {} },
        ]}
      />
    ));
    (page.getByRole("button", { name: "Theme" }).element() as HTMLElement).focus();
    await press("{ArrowDown}");
    await press("d");
    expect(focused()?.textContent).toContain("Dark");
  });

  test("Escape closes and returns focus; type-ahead jumps to an item", async () => {
    render(() => <Menu label="View" items={entries([], "View")} />);
    const trigger = page.getByRole("button", { name: "View" }).element() as HTMLElement;
    trigger.focus();
    await press("{ArrowUp}");
    expect(focused()?.textContent).toContain("View Gamma");
    await press("v");
    expect(focused()?.textContent).toContain("View Alpha");
    await press("{Escape}");
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(focused()).toBe(trigger);
  });

  test("hover switches menus only while the menu bar is open", async () => {
    render(() => (
      <MenuGroup label="Menus">
        <Menu label="File" items={entries([], "File")} />
        <Menu label="View" items={entries([], "View")} />
        <Menu label="Debug" items={entries([], "Debug")} />
      </MenuGroup>
    ));
    const file = page.getByRole("button", { name: "File" });
    await userEvent.hover(file);
    expect(document.querySelector(":popover-open")).toBeNull();

    await userEvent.click(file);
    await expect.element(page.getByRole("menu")).toHaveAccessibleName("File");
    await userEvent.hover(page.getByRole("button", { name: "View" }));
    await expect.element(page.getByRole("menu")).toHaveAccessibleName("View");
    await userEvent.hover(page.getByRole("button", { name: "Debug" }));
    await expect.element(page.getByRole("menuitem", { name: "Debug Alpha" })).toHaveFocus();

    await press("{Escape}");
    await userEvent.hover(file);
    expect(document.querySelector(":popover-open")).toBeNull();
  });

  test("Left and Right move between menus in a group, like a menu bar", async () => {
    render(() => (
      <MenuGroup label="Menus">
        <Menu label="File" items={entries([], "File")} />
        <Menu label="Edit" items={entries([], "Edit")} />
        <Menu label="Debug" items={entries([], "Debug")} />
      </MenuGroup>
    ));
    (page.getByRole("button", { name: "File" }).element() as HTMLElement).focus();
    await press("{ArrowDown}");
    await press("{ArrowRight}");
    expect(focused()?.textContent).toContain("Edit Alpha");
    await press("{ArrowRight}{ArrowRight}");
    expect(focused()?.textContent).toContain("File Alpha");
    await press("{ArrowLeft}");
    expect(focused()?.textContent).toContain("Debug Alpha");
    expect(document.querySelectorAll(":popover-open")).toHaveLength(1);
    await expectAccessible();
  });

  test("a stationary pointer over a menu button does not steal focus from arrow-key navigation", async () => {
    render(() => (
      <MenuGroup label="Menus">
        <Menu label="File" items={entries([], "File")} />
        <Menu label="Edit" items={entries([], "Edit")} />
        <Menu label="Debug" items={entries([], "Debug")} />
      </MenuGroup>
    ));
    await userEvent.hover(page.getByRole("button", { name: "File" }));
    cleanup();

    render(() => (
      <MenuGroup label="Menus">
        <Menu label="File" items={entries([], "File")} />
        <Menu label="Edit" items={entries([], "Edit")} />
        <Menu label="Debug" items={entries([], "Debug")} />
      </MenuGroup>
    ));
    const fileBtn = page.getByRole("button", { name: "File" }).element() as HTMLElement;
    fileBtn.focus();
    fileBtn.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    focused()?.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    expect(focused()?.textContent).toContain("Edit Alpha");
    await new Promise<void>((resolve) => {
      requestAnimationFrame(() => {
        requestAnimationFrame(() => resolve());
      });
    });
    expect(focused()?.textContent).toContain("Edit Alpha");

    await userEvent.hover(page.getByRole("button", { name: "Debug" }));
    await expect.element(page.getByRole("menuitem", { name: "Debug Alpha" })).toHaveFocus();
  });

  test("stays inside a phone-sized viewport when opened at the right edge", async () => {
    await page.viewport(390, 844);
    render(() => (
      <div style={{ display: "flex", "justify-content": "flex-end" }}>
        <Menu label="Me" items={entries([], "Account")} placement="bottom-end" />
      </div>
    ));
    await userEvent.click(page.getByRole("button", { name: "Me" }));
    flush();
    const panel = document.querySelector(":popover-open") as HTMLElement;
    const box = panel.getBoundingClientRect();
    expect(box.left).toBeGreaterThanOrEqual(0);
    expect(box.right).toBeLessThanOrEqual(document.documentElement.clientWidth);
    await page.viewport(1440, 900);
  });

  test("renders link items as real anchors so middle-click and new-tab work", async () => {
    render(() => (
      <Menu
        label="Account"
        items={[
          { kind: "link", id: "account", label: "Account", href: "/app/account" },
          { kind: "link", id: "orgs", label: "Organizations", href: "/app/orgs" },
          { kind: "item", id: "sign-out", label: "Sign out", run: () => {} },
        ]}
      />
    ));
    const trigger = page.getByRole("button", { name: "Account" }).element() as HTMLElement;
    trigger.focus();

    await press("{ArrowDown}");
    const account = page.getByRole("menuitem", { name: "Account" }).element() as HTMLAnchorElement;
    expect(account.tagName).toBe("A");
    expect(account.getAttribute("href")).toBe("/app/account");
    expect(focused()).toBe(account);

    await press("{ArrowDown}");
    const orgs = page
      .getByRole("menuitem", { name: "Organizations" })
      .element() as HTMLAnchorElement;
    expect(orgs.tagName).toBe("A");
    expect(orgs.getAttribute("href")).toBe("/app/orgs");
    expect(focused()).toBe(orgs);

    await expectAccessible();

    // Prevent full navigation in the test iframe while still exercising the click handler.
    account.addEventListener("click", (event) => event.preventDefault());
    await userEvent.click(account);
    flush();
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
  });
});

describe("Dialog", () => {
  test("traps Tab, closes on Escape, and hands focus back", async () => {
    const [open, setOpen] = createSignal(false);
    render(() => (
      <>
        <Button onClick={() => setOpen(true)}>Open</Button>
        <Button>Outside</Button>
        <Dialog open={open()} onClose={() => setOpen(false)} title="Rename">
          <input aria-label="Name" />
          <Button>Save</Button>
        </Dialog>
      </>
    ));
    const opener = page.getByRole("button", { name: "Open" }).element() as HTMLElement;
    opener.focus();
    await userEvent.click(opener);
    flush();

    const dialog = document.querySelector("dialog") as HTMLDialogElement;
    expect(dialog.open).toBe(true);
    const order: string[] = [];
    for (let i = 0; i < 3; i += 1) {
      order.push(
        (focused() as HTMLElement).getAttribute("aria-label") ?? focused()?.textContent ?? "",
      );
      await press("{Tab}");
    }
    // Tab from the last control wraps to the first, and Shift+Tab from the first wraps back.
    expect(order).toEqual(["Close", "Name", "Save"]);
    expect(focused()?.getAttribute("aria-label")).toBe("Close");
    await press("{Shift>}{Tab}{/Shift}");
    expect(focused()?.textContent).toBe("Save");
    expect(dialog.contains(focused())).toBe(true);
    await expectAccessible();

    await press("{Escape}");
    expect(open()).toBe(false);
    expect(dialog.open).toBe(false);
    expect(focused()).toBe(opener);
  });
});

test("a tap inside a short sheet keeps it open; a tap on the backdrop closes it", async () => {
  const [open, setOpen] = createSignal(true);
  render(() => (
    <Dialog open={open()} onClose={() => setOpen(false)} title="Navigation" variant="sheet">
      <p>Short</p>
    </Dialog>
  ));
  const dialog = document.querySelector("dialog") as HTMLDialogElement;
  const box = dialog.getBoundingClientRect();
  await userEvent.click(dialog, { position: { x: box.width / 2, y: box.height - 20 } });
  flush();
  expect(open()).toBe(true);
  await userEvent.click(document.body, {
    position: { x: box.right + 40, y: box.height / 2 },
  });
  flush();
  expect(open()).toBe(false);
});

describe("CommandPalette", () => {
  test("ranks 1,000 indexed commands within a keystroke budget", PERF, async () => {
    const match = commandIndex(
      Array.from({ length: 1000 }, (_, i) => ({
        id: String(i),
        title: `Checkout service production node ${i}`,
        group: "Machines",
        keywords: "hosts agents servers dev linux",
        run: () => {},
      })),
    );
    const costs = await measure(30, (step) => {
      const matches = match(step % 2 ? "prod node" : "ckts");
      expect(matches).toHaveLength(1000);
    });
    expectBudget("1k command ranking", costs, "p95", 5);
  });

  test("filters as you type, moves with arrows, and runs on Enter", async () => {
    const ran: string[] = [];
    const commands: Command[] = ["Debugger", "Dashboards", "Machines"].map((title) => ({
      id: title,
      title,
      group: "Go to",
      run: () => ran.push(title),
    }));
    const [open, setOpen] = createSignal(true);
    render(() => (
      <CommandPalette open={open()} onClose={() => setOpen(false)} commands={commands} />
    ));

    const input = page.getByRole("combobox", { name: "Search commands" }).element();
    expect(focused()).toBe(input);
    await expectAccessible();

    await userEvent.keyboard("d");
    flush();
    const options = () =>
      [...document.querySelectorAll('[role="option"]')].map((each) => each.textContent);
    expect(options()).toEqual(["DebuggerGo to", "DashboardsGo to"]);
    await press("{ArrowDown}");
    expect(input.getAttribute("aria-activedescendant")).toBe(
      document.querySelectorAll('[role="option"]')[1]?.id,
    );
    await press("{Enter}");
    await expect.poll(() => ran).toEqual(["Dashboards"]);
    expect(open()).toBe(false);
  });

  test("says so when nothing matches", async () => {
    render(() => <CommandPalette open onClose={() => {}} commands={[]} />);
    await userEvent.keyboard("zzz");
    flush();
    expect(page.getByText("No commands match “zzz”.").element()).toBeTruthy();
  });
});

describe("Tabs", () => {
  test("a tab whose label changes keeps focus", () => {
    const [count, setCount] = createSignal(0);
    render(() => (
      <Tabs
        label="Views"
        tabs={[{ id: "logs", label: `Logs ${count()}` }]}
        selected="logs"
        onSelect={() => {}}
      >
        <p />
      </Tabs>
    ));
    document.querySelector<HTMLElement>('[role="tab"]')?.focus();
    act(() => setCount(3));
    expect(focused()?.textContent).toBe("Logs 3");
  });

  test("arrows, Home, and End select tabs with one tab stop", async () => {
    const [selected, setSelected] = createSignal("flame");
    render(() => (
      <Tabs
        label="Views"
        tabs={[
          { id: "flame", label: "Flamegraph" },
          { id: "functions", label: "Top Functions" },
          { id: "tree", label: "Call Tree" },
        ]}
        selected={selected()}
        onSelect={setSelected}
      >
        <p>{selected()}</p>
      </Tabs>
    ));
    const tabs = () => [...document.querySelectorAll<HTMLElement>('[role="tab"]')];
    expect(tabs().map((tab) => tab.tabIndex)).toEqual([0, -1, -1]);
    tabs()[0]?.focus();
    await press("{ArrowLeft}");
    expect(selected()).toBe("tree");
    expect(focused()?.textContent).toBe("Call Tree");
    await press("{Home}");
    expect(selected()).toBe("flame");
    await press("{ArrowRight}");
    expect(selected()).toBe("functions");
    expect(tabs().map((tab) => tab.tabIndex)).toEqual([-1, 0, -1]);
    await expectAccessible();
  });
});

describe("Button", () => {
  for (const theme of ["light", "dark"] as const) {
    test(`a primary button that enables shows its fill at once in ${theme}`, async () => {
      setPrefs({ mode: theme });
      const [off, setOff] = createSignal(true);
      render(() => (
        <Button variant="primary" disabled={off()}>
          Start
        </Button>
      ));
      const button = page.getByRole("button", { name: "Start" }).element() as HTMLButtonElement;
      settleTransitions();
      await new Promise(requestAnimationFrame);
      setOff(false);
      flush();
      // A fill that fades in from the disabled white sits under white text for a moment.
      const style = getComputedStyle(button);
      expect(button.getAnimations()).toEqual([]);
      expect(style.backgroundColor).not.toBe(style.color);
      expect(style.backgroundColor).toBe(getComputedStyle(button).borderTopColor);
    });
  }
});

describe("the rest of the kit", () => {
  test("popover opens, focuses its content, and closes on Escape", async () => {
    render(() => (
      <Popover label="Range" title="Time range">
        <Button>Last hour</Button>
      </Popover>
    ));
    const trigger = page.getByRole("button", { name: "Range" }).element() as HTMLElement;
    await userEvent.click(trigger);
    flush();
    expect(focused()?.textContent).toBe("Last hour");
    await expectAccessible();
    await press("{Escape}");
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(focused()).toBe(trigger);
  });

  test("filter chips toggle and remove", async () => {
    const [active, setActive] = createSignal(true);
    let removed = false;
    render(() => (
      <FilterChip
        name="env"
        value="prod"
        active={active()}
        onToggle={() => setActive(!active())}
        onRemove={() => {
          removed = true;
        }}
      />
    ));
    const main = page.getByRole("button", { name: "Filter env=prod", exact: true });
    expect(main.element().getAttribute("aria-pressed")).toBe("true");
    await userEvent.click(main);
    flush();
    expect(main.element().getAttribute("aria-pressed")).toBe("false");
    await expectAccessible();
    await userEvent.click(page.getByRole("button", { name: "Remove filter env=prod" }));
    expect(removed).toBe(true);
  });

  test("toasts announce politely and dismiss", async () => {
    render(() => <ToastRegion />);
    act(() => toast({ message: "Link copied", tone: "ok", timeout: 0 }));
    const region = document.querySelector('[aria-live="polite"]');
    expect(region?.textContent).toContain("Link copied");
    await expectAccessible();
    await userEvent.click(page.getByRole("button", { name: "Dismiss notification" }));
    flush();
    expect(region?.textContent).not.toContain("Link copied");
  });

  test("empty, loading, and error states are accessible in both themes", async () => {
    render(() => (
      <main>
        <EmptyState title="No sessions yet" />
        <LoadingState label="Loading sessions…" />
        <ErrorState title="Could not load" error={new Error("500")} onRetry={() => {}} />
      </main>
    ));
    for (const each of ["light", "dark"] as const) {
      act(() => setPrefs({ mode: each }));
      await expectAccessible();
    }
  });
});

describe("tokens", () => {
  test("every button variant is accessible in both themes", async () => {
    render(() => (
      <main>
        <Button>Default</Button>
        <Button variant="primary">Primary</Button>
        <Button variant="ghost">Ghost</Button>
        <Button variant="danger">Danger</Button>
        <Button disabled>Disabled</Button>
      </main>
    ));
    for (const each of ["light", "dark"] as const) {
      act(() => setPrefs({ mode: each }));
      await expectAccessible();
    }
  });

  test("mode and density change the look through tokens alone", () => {
    render(() => <Button>Plain</Button>);
    const button = page.getByRole("button", { name: "Plain" }).element();
    const look = () => {
      settleTransitions();
      const style = getComputedStyle(button);
      return { bg: style.backgroundColor, ink: style.color, height: style.minHeight };
    };

    act(() => setPrefs({ mode: "light" }));
    const light = look();
    act(() => setPrefs({ mode: "dark" }));
    const dark = look();
    expect(dark.bg).not.toBe(light.bg);
    expect(dark.ink).not.toBe(light.ink);

    act(() => setPrefs({ density: "comfortable" }));
    expect(look().height).toBe("32px");
    act(() => setPrefs({ density: "compact" }));
    expect(look().height).toBe("26px");
    expect(JSON.parse(localStorage.getItem("microscope-prefs") ?? "")).toMatchObject({
      mode: "dark",
      density: "compact",
    });
  });

  test("system mode follows the OS setting", async () => {
    act(() => setPrefs({ mode: "system" }));
    applyPrefs();
    expect(document.documentElement.dataset.mode).toBeUndefined();
    await page.viewport(1440, 900);
    const scheme = getComputedStyle(document.documentElement).colorScheme;
    expect(scheme).toBe("light dark");
  });

  test("phone widths get 44px touch targets", async () => {
    await page.viewport(390, 844);
    render(() => <Button>Tap</Button>);
    const box = page.getByRole("button", { name: "Tap" }).element().getBoundingClientRect();
    expect(box.height).toBeGreaterThanOrEqual(44);
    expect(box.width).toBeGreaterThanOrEqual(44);
    await page.viewport(1440, 900);
  });
});
