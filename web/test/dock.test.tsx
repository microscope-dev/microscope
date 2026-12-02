import { flush } from "solid-js";
import { describe, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { createDock, type Dock, DockView, type PaneSpec } from "../src/dock/Dock";
import { group, panesOf, split } from "../src/dock/layout";
import { act, expectAccessible, render } from "./render";

const PANES: PaneSpec[] = ["a", "b", "c", "d"].map((id) => ({
  id,
  title: `Pane ${id.toUpperCase()}`,
  render: () => <input aria-label={`Field ${id}`} />,
}));

const PRESETS = [
  {
    id: "default",
    label: "Default",
    layout: split("row", [group(["a", "b"]), split("column", [group(["c"]), group(["d"])])]),
  },
  { id: "one", label: "One", layout: group(["a", "b", "c", "d"]) },
];

function mount(width: number, height = 700): Dock {
  let dock: Dock | undefined;
  render(() => {
    dock = createDock({ workspace: "test", panes: PANES, presets: PRESETS });
    return (
      <div style={{ display: "flex", width: `${width}px`, height: `${height}px` }}>
        <DockView dock={dock} label="Test panes" />
      </div>
    );
  });
  if (!dock) {
    throw new Error("dock did not mount");
  }
  return dock;
}

const tab = (name: string) => page.getByRole("tab", { name, exact: true });
const visiblePanels = () =>
  [...document.querySelectorAll<HTMLElement>("[data-pane]")]
    .filter((each) => !each.hidden)
    .map((each) => each.dataset.pane)
    .toSorted();

const press = async (keys: string) => {
  await userEvent.keyboard(keys);
  flush();
};

describe("Dock", () => {
  test("desktop shows every group's active pane and drags a tab to an edge", async () => {
    await page.viewport(1440, 900);
    const dock = mount(1200);
    expect(visiblePanels()).toEqual(["a", "c", "d"]);

    // Drag B from A's group onto the right edge of D's group: D splits, B gets its own group.
    const target = page.getByRole("tabpanel", { name: "Pane D" });
    const box = target.element().getBoundingClientRect();
    await userEvent.dragAndDrop(tab("Pane B"), target, {
      targetPosition: { x: box.width - 5, y: box.height / 2 },
    });
    flush();
    expect(dock.layout()).toEqual(
      split("row", [
        group(["a"]),
        split("column", [group(["c"]), split("row", [group(["d"]), group(["b"])])]),
      ]),
    );
    expect(visiblePanels()).toEqual(["a", "b", "c", "d"]);
    expect(document.activeElement?.textContent).toContain("Pane B");

    // A center drop makes it a tab in that group.
    await userEvent.dragAndDrop(tab("Pane B"), page.getByRole("tabpanel", { name: "Pane A" }));
    flush();
    expect(panesOf(dock.layout())).toEqual(["a", "b", "c", "d"]);
    expect(dock.layout()).toEqual(
      split("row", [group(["a", "b"], "b"), split("column", [group(["c"]), group(["d"])])]),
    );
    await expectAccessible();
  });

  test("a stored layout survives a remount, and a corrupt one falls back to the preset", async () => {
    await page.viewport(1440, 900);
    const dock = mount(1200);
    act(() => dock.applyPreset("one"));
    const stored = localStorage.getItem("microscope-dock:test");
    expect(JSON.parse(stored ?? "null")).toEqual({ v: 1, layout: PRESETS[1]?.layout });

    const again = mount(1200);
    expect(again.layout()).toEqual(PRESETS[1]?.layout);

    localStorage.setItem("microscope-dock:test", '{"v":1,"layout":{"kind":"split"}}');
    expect(mount(1200).layout()).toEqual(PRESETS[0]?.layout);
  });

  test("resize handles move with the keyboard and with the mouse", async () => {
    await page.viewport(1440, 900);
    const dock = mount(1000);
    const handle = page.getByRole("separator", { name: "Resize Pane A and Pane C, Pane D" });
    expect(handle.element().getAttribute("aria-valuenow")).toBe("50");
    (handle.element() as HTMLElement).focus();
    await press("{ArrowRight}{ArrowRight}");
    expect(handle.element().getAttribute("aria-valuenow")).toBe("54");
    await press("{Shift>}{ArrowLeft}{/Shift}");
    expect(handle.element().getAttribute("aria-valuenow")).toBe("44");

    const paneC = page.getByRole("tabpanel", { name: "Pane C" });
    const dropX = paneC.element().getBoundingClientRect().left + 60;
    // Grab it near the top, clear of where the C | D handle crosses it.
    await userEvent.dragAndDrop(handle, paneC, {
      sourcePosition: { x: 3, y: 40 },
      targetPosition: { x: 60, y: 50 },
    });
    flush();
    const layout = dock.layout();
    const share = layout?.kind === "split" ? (layout.sizes[0] ?? 0) : 0;
    // The boundary followed the pointer, within a pixel or two of where it was dropped.
    expect(Math.abs(share * 1000 - dropX)).toBeLessThan(3);
    expect(JSON.parse(localStorage.getItem("microscope-dock:test") ?? "{}").layout).toEqual(layout);
  });

  test("keyboard: tabs switch with arrows, F6 cycles panes, Alt+Shift+Arrow moves, Delete closes", async () => {
    await page.viewport(1440, 900);
    const dock = mount(1200);
    (tab("Pane A").element() as HTMLElement).focus();
    await press("{ArrowRight}");
    expect(document.activeElement?.textContent).toContain("Pane B");
    expect(visiblePanels()).toEqual(["b", "c", "d"]);

    await press("{F6}");
    expect((document.activeElement as HTMLElement).dataset.pane).toBe("b");
    await press("{F6}");
    expect((document.activeElement as HTMLElement).dataset.pane).toBe("c");
    // Backward from C: B, then wrap around to D.
    await press("{Shift>}{F6}{F6}{/Shift}");
    expect((document.activeElement as HTMLElement).dataset.pane).toBe("d");

    (tab("Pane B").element() as HTMLElement).focus();
    await press("{Alt>}{Shift>}{ArrowRight}{/Shift}{/Alt}");
    expect(panesOf(dock.layout())).toEqual(["a", "c", "b", "d"]);
    expect(document.activeElement?.textContent).toContain("Pane B");

    await press("{Delete}");
    expect(panesOf(dock.layout())).toEqual(["a", "c", "d"]);
    expect(document.activeElement?.textContent).toContain("Pane C");
    await expectAccessible();
  });

  test("closing every pane offers a reset", async () => {
    await page.viewport(1440, 900);
    const dock = mount(1200);
    for (const each of ["a", "b", "c", "d"]) {
      await userEvent.click(page.getByRole("tab", { name: `Pane ${each.toUpperCase()}` }));
      await press("{Delete}");
    }
    expect(dock.layout()).toBeNull();
    await userEvent.click(page.getByRole("button", { name: "Reset layout" }));
    flush();
    expect(dock.layout()).toEqual(PRESETS[0]?.layout);
  });

  test("tablet shows two panes side by side and swaps them from either tab strip", async () => {
    await page.viewport(820, 1180);
    mount(800, 900);
    expect(visiblePanels()).toEqual(["a", "c"]);
    const strips = page.getByRole("tablist", { name: "Panes" });
    expect(strips.elements()).toHaveLength(2);

    await userEvent.click(strips.nth(1).getByRole("tab", { name: "Pane D" }));
    flush();
    expect(visiblePanels()).toEqual(["a", "d"]);
    // Picking the right pane on the left swaps the two.
    await userEvent.click(strips.nth(0).getByRole("tab", { name: "Pane D" }));
    flush();
    const left = document.querySelector<HTMLElement>("[data-pane='d']");
    const right = document.querySelector<HTMLElement>("[data-pane='a']");
    expect(left?.hidden).toBe(false);
    expect(right?.hidden).toBe(false);
    expect(left?.getBoundingClientRect().left).toBeLessThan(
      right?.getBoundingClientRect().left ?? 0,
    );
    await expectAccessible();
  });

  test("phone shows one pane and a 44px bottom switcher; panes keep their state", async () => {
    await page.viewport(390, 844);
    mount(390, 700);
    expect(visiblePanels()).toEqual(["a"]);
    await userEvent.fill(page.getByRole("textbox", { name: "Field a" }), "kept");

    const switcher = page.getByRole("tablist", { name: "Panes" });
    for (const each of switcher.getByRole("tab").elements()) {
      expect(each.getBoundingClientRect().height).toBeGreaterThanOrEqual(44);
      expect(each.getBoundingClientRect().width).toBeGreaterThanOrEqual(44);
    }
    await userEvent.click(switcher.getByRole("tab", { name: "Pane C" }));
    flush();
    expect(visiblePanels()).toEqual(["c"]);
    await press("{ArrowLeft}");
    expect(visiblePanels()).toEqual(["b"]);
    await userEvent.click(switcher.getByRole("tab", { name: "Pane A" }));
    flush();
    expect(
      (page.getByRole("textbox", { name: "Field a" }).element() as HTMLInputElement).value,
    ).toBe("kept");
    await expectAccessible();
  });
});
