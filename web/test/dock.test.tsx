import { flush } from "solid-js";
import { describe, expect, test } from "vitest";
import { page, userEvent } from "vitest/browser";

import { nextFrame } from "../src/charts/canvas";
import { createDock, definePanes, type Dock, DockView } from "../src/dock/Dock";
import { group, panesOf, split } from "../src/dock/layout";
import { expectBudget, measure, PERF } from "./perf";
import { act, expectAccessible, render } from "./render";

const PANES = definePanes(
  { product: { id: "test" } },
  ["a", "b", "c", "d"].map((id) => ({
    id,
    title: `Pane ${id.toUpperCase()}`,
    render: () => <input aria-label={`Field ${id}`} />,
  })),
);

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
    dock = createDock({ panes: PANES, context: () => null, presets: PRESETS });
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
const tabElement = (name: string) => tab(name).element();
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
    expect(JSON.parse(localStorage.getItem("microscope-dock:test") ?? "{}").layout).toEqual(
      dock.layout(),
    );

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

  test("middle-click closes the targeted desktop tab without selecting a background pane", async () => {
    await page.viewport(1440, 900);
    const dock = mount(1200);
    act(() => dock.applyPreset("one"));

    await userEvent.click(tab("Pane B"), { button: "right" });
    expect(dock.layout()).toEqual(PRESETS[1]?.layout);
    await userEvent.click(tab("Pane B"), { button: "middle" });
    expect(dock.layout()).toEqual(group(["a", "c", "d"]));
    expect(visiblePanels()).toEqual(["a"]);

    await userEvent.click(tab("Pane A"), { button: "middle" });
    expect(visiblePanels()).toEqual(["c"]);
    expect(document.activeElement).toBe(tabElement("Pane C"));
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

  test("tablet tabs switch from the keyboard, are 44px tall, and a chosen tab is saved", async () => {
    await page.viewport(820, 1180);
    const dock = mount(800, 900);
    const strips = page.getByRole("tablist", { name: "Panes" });
    const left = strips.nth(0).getByRole("tab", { name: "Pane A" }).element() as HTMLElement;
    expect(left.getBoundingClientRect().height).toBeGreaterThanOrEqual(44);
    left.focus();
    await press("{ArrowRight}");
    expect(document.activeElement?.textContent).toContain("Pane B");
    expect(visiblePanels()).toEqual(["b", "c"]);
    await press("{End}");
    expect(document.activeElement?.textContent).toContain("Pane D");
    // D moves to the left; the right shows the first group's visible tab, now B.
    expect(visiblePanels()).toEqual(["b", "d"]);
    // Switching tabs is part of the layout, so it survives a reload.
    expect(JSON.parse(localStorage.getItem("microscope-dock:test") ?? "{}").layout).toEqual(
      dock.layout(),
    );
    expect(dock.layout()).not.toEqual(PRESETS[0]?.layout);
  });

  test("resizing keeps the tab DOM and stays under 4ms a frame", PERF, async () => {
    await page.viewport(1440, 900);
    mount(1200);
    const before = tabElement("Pane A");
    const handle = page.getByRole("separator", { name: "Resize Pane A and Pane C, Pane D" });
    const box = handle.element().getBoundingClientRect();
    const element = handle.element() as HTMLElement;
    const at = (x: number) =>
      new PointerEvent("pointermove", {
        pointerId: 1,
        clientX: x,
        clientY: box.top + 50,
        bubbles: true,
      });
    element.dispatchEvent(
      new PointerEvent("pointerdown", {
        pointerId: 1,
        button: 0,
        clientX: box.left,
        clientY: box.top + 50,
        bubbles: true,
      }),
    );
    const costs = await measure(30, (step) => {
      element.dispatchEvent(at(box.left + (step % 2 === 0 ? step : -step) * 3));
      flush();
      void document.querySelector("[data-pane='c']")?.getBoundingClientRect();
    });
    element.dispatchEvent(new PointerEvent("pointerup", { pointerId: 1, bubbles: true }));
    flush();
    await nextFrame();
    // The same button: resizing moved its frame without rebuilding its tabs.
    expect(tabElement("Pane A")).toBe(before);
    expectBudget("dock resize frame", costs, "p95", 4);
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

describe("pane registries", () => {
  const text = (id: string, title: string) => ({ id, title, render: () => <p>{title}</p> });
  // The mock reuses a pane id the capture workspace has, as another product well might.
  const MOCK = definePanes({ product: { id: "mock" } }, [
    text("spikes", "Spikes"),
    text("flamegraph", "Mock flame"),
  ]);
  const CAPTURE = definePanes({ product: { id: "other" }, workspace: "capture" }, [
    text("flamegraph", "Flamegraph"),
    text("functions", "Top Functions"),
  ]);
  const only = (id: string) => [{ id: "only", label: "Only", layout: group([id]) }];
  const stored = (key: string) => localStorage.getItem(`microscope-dock:${key}`);

  test("a product's panes never show in another product's workspace", () => {
    let mock: Dock | undefined;
    render(() => {
      mock = createDock({ panes: MOCK, context: () => null, presets: only("flamegraph") });
      return null;
    });
    act(() => mock?.show("spikes"));
    expect(stored("mock")).toContain("spikes");
    expect(stored("other-capture")).toBeNull();

    // Even a capture layout that names the mock's panes, such as one saved by a bad build.
    localStorage.setItem(
      "microscope-dock:other-capture",
      JSON.stringify({ v: 1, layout: group(["functions", "spikes"]) }),
    );
    let capture: Dock | undefined;
    render(() => {
      capture = createDock({ panes: CAPTURE, context: () => null, presets: only("functions") });
      return null;
    });
    if (!capture) {
      throw new Error("dock did not mount");
    }
    expect(panesOf(capture.layout())).not.toContain("spikes");
    const labels = capture.viewItems().map((each) => ("label" in each ? each.label : ""));
    expect(labels).toContain("Show Top Functions");
    expect(labels.filter((each) => each.includes("Spikes"))).toEqual([]);
    expect(() => capture?.show("spikes")).toThrow(/no pane spikes/u);
  });

  test("a preset may only use its own registry's panes", () => {
    render(() => {
      expect(() =>
        createDock({ panes: CAPTURE, context: () => null, presets: only("spikes") }),
      ).toThrow(/names spikes/u);
      return null;
    });
  });

  test("a registry lists each pane once and keeps its own storage key", () => {
    expect(() =>
      definePanes({ product: { id: "mock" } }, [text("a", "A"), text("a", "Again")]),
    ).toThrow(/twice/u);
    expect(CAPTURE.key).toBe("other-capture");
    expect(MOCK.key).toBe("mock");
  });
});
