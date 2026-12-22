import { afterEach, expect, test, vi } from "vitest";

import { createTimeSelection, type WindowNs } from "../src/time/drag";

const origin = 1_764_000_000_000_000_001n;
const chart = (from: bigint, to: bigint) => ({ from: origin + from, to: origin + to });

let controller = new AbortController();
afterEach(() => {
  controller.abort();
  controller = new AbortController();
  document.body.replaceChildren();
});

function setup(...windows: WindowNs[]) {
  const on = { select: vi.fn(), widen: vi.fn(), settle: vi.fn() };
  const selection = createTimeSelection(on);
  const elements = windows.map((window) => {
    const element = document.createElement("div");
    element.style.cssText = "position: relative; width: 200px; height: 50px";
    document.body.append(element);
    selection.attach(element, () => window, controller.signal);
    return element;
  });
  const shade = (index: number) => elements[index]?.lastElementChild as HTMLElement;
  const pointer = (type: string, x: number, init: PointerEventInit = {}) => {
    const element = elements[0];
    if (!element) throw new Error("no chart");
    vi.spyOn(element, "setPointerCapture").mockImplementation(() => {});
    const clientX = element.getBoundingClientRect().left + x;
    element.dispatchEvent(
      new PointerEvent(type, { pointerId: 1, isPrimary: true, bubbles: true, clientX, ...init }),
    );
  };
  return { ...on, selection, elements, shade, pointer };
}

test("a drag either way selects its exact time and shades every chart", () => {
  const { select, settle, selection, shade, pointer } = setup(chart(0n, 200n), chart(100n, 300n));
  pointer("pointerdown", 150);
  pointer("pointermove", 50);
  expect(selection.dragging()).toBe(true);
  expect(shade(0)).toBeVisible();
  expect(shade(0).style.left).toBe("25%");
  expect(shade(0).style.right).toBe("25%");
  // The other chart starts later, so it shows less of the same time.
  expect(shade(1).style.left).toBe("0%");
  expect(shade(1).style.right).toBe("75%");
  expect(settle).not.toHaveBeenCalled();
  pointer("pointerup", 50);
  expect(select).toHaveBeenCalledExactlyOnceWith({ from: origin + 50n, to: origin + 150n });
  expect(selection.dragging()).toBe(false);
  expect(settle).toHaveBeenCalledOnce();
  expect(shade(0)).not.toBeVisible();
  expect(shade(1)).not.toBeVisible();
});

test("a drag past the edge stops at it", () => {
  const { select, pointer } = setup(chart(0n, 200n));
  pointer("pointerdown", 100);
  pointer("pointermove", 900);
  pointer("pointerup", 900);
  expect(select).toHaveBeenCalledWith({ from: origin + 100n, to: origin + 200n });
});

test("a click stays a click, and the one that ends a drag does not reach the chart", async () => {
  const { select, elements, pointer } = setup(chart(0n, 200n));
  const click = vi.fn();
  elements[0]?.addEventListener("click", click);
  pointer("pointerdown", 100);
  pointer("pointermove", 103);
  pointer("pointerup", 103);
  elements[0]?.click();
  expect(select).not.toHaveBeenCalled();
  expect(click).toHaveBeenCalledOnce();
  pointer("pointerdown", 100);
  pointer("pointermove", 150);
  pointer("pointerup", 150);
  elements[0]?.click();
  expect(click).toHaveBeenCalledOnce();
  // Later clicks count again.
  await expect
    .poll(() => {
      elements[0]?.click();
      return click.mock.calls.length;
    })
    .toBeGreaterThan(1);
});

test("Escape, a cancelled touch, or a redrawn chart ends the drag without zooming", () => {
  const { select, settle, selection, pointer } = setup(chart(0n, 200n));
  const start = () => {
    pointer("pointerdown", 20);
    pointer("pointermove", 80);
    expect(selection.dragging()).toBe(true);
  };
  start();
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
  expect(selection.dragging()).toBe(false);
  pointer("pointerup", 80);
  start();
  pointer("pointercancel", 80);
  expect(selection.dragging()).toBe(false);
  start();
  controller.abort();
  expect(selection.dragging()).toBe(false);
  expect(settle).toHaveBeenCalledTimes(3);
  expect(select).not.toHaveBeenCalled();
});

test("other buttons and second fingers do not drag, and a double click zooms out", () => {
  const { select, widen, selection, elements, pointer } = setup(chart(0n, 200n));
  for (const init of [{ button: 2 }, { isPrimary: false, pointerId: 2 }]) {
    pointer("pointerdown", 20, init);
    pointer("pointermove", 80, init);
    expect(selection.dragging()).toBe(false);
    pointer("pointerup", 80, init);
  }
  elements[0]?.dispatchEvent(new MouseEvent("dblclick"));
  expect(widen).toHaveBeenCalledOnce();
  expect(select).not.toHaveBeenCalled();
});
