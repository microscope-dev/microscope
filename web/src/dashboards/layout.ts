import { onCleanup } from "solid-js";

import { boundedHeight, type Dashboard, type Panel, panelHeight, withPanelHeight } from "./model";

// Each track is 12px plus the 12px gutter. Six tracks cover the header and footer.
const step = 24;
export const rows = (height: number) => Math.ceil(height / step) + 6;

type Action = "move" | "resize";
export type Size = { width: number; height: number };

function resized(panel: Panel, columns: number, tracks: number): Size {
  return {
    width: Math.max(1, Math.min(12, panel.width + columns)),
    height: boundedHeight(panelHeight(panel.view) + tracks * step),
  };
}

function apply(board: Dashboard, from: number, to: number, size: Size) {
  const panel = board.panels[from];
  if (!panel) return board;
  const panels = [...board.panels];
  if (from === to) {
    const { width, height } = size;
    const view =
      height === panelHeight(panel.view) ? panel.view : withPanelHeight(panel.view, height);
    if (width === panel.width && view === panel.view) return board;
    panels[from] = { ...panel, width, view };
  } else {
    panels.splice(from, 1);
    panels.splice(to, 0, panel);
  }
  return { ...board, panels };
}

function nearest(boxes: DOMRect[], x: number, y: number) {
  let best = Infinity;
  let index = 0;
  boxes.forEach((box, i) => {
    const dx = Math.max(box.left - x, 0, x - box.right);
    const dy = Math.max(box.top - y, 0, y - box.bottom);
    const distance = dx * dx + dy * dy;
    if (distance < best) {
      best = distance;
      index = i;
    }
  });
  return index;
}

function positions(cards: HTMLElement[]) {
  return cards.map((card) => card.getBoundingClientRect());
}

function animate(cards: HTMLElement[], before: DOMRect[], skip?: HTMLElement) {
  if (matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  for (const card of cards) for (const animation of card.getAnimations()) animation.cancel();
  const after = positions(cards);
  cards.forEach((card, i) => {
    const a = before[i],
      b = after[i];
    if (card === skip || !a || !b || (a.left === b.left && a.top === b.top)) return;
    card.animate(
      [{ transform: `translate(${a.left - b.left}px,${a.top - b.top}px)` }, { transform: "none" }],
      { duration: 150, easing: "ease-out" },
    );
  });
}

export function createLayout(board: () => Dashboard, change: (next: Dashboard) => void) {
  let cancel: (() => void) | undefined;
  onCleanup(() => cancel?.());

  function key(event: KeyboardEvent, panel: Panel, action: Action) {
    if (cancel || !["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown"].includes(event.key)) return;
    event.preventDefault();
    const handle = event.currentTarget as HTMLElement;
    const grid = handle.closest<HTMLElement>("[data-panel-grid]");
    if (!grid) return;
    const cards = Array.from(grid.querySelectorAll<HTMLElement>("[data-panel]"));
    const before = positions(cards);
    const current = board();
    const from = current.panels.indexOf(panel);
    const delta = event.key === "ArrowLeft" || event.key === "ArrowUp" ? -1 : 1;
    const vertical = event.key === "ArrowDown" || event.key === "ArrowUp";
    const to = action === "move" ? Math.max(0, Math.min(cards.length - 1, from + delta)) : from;
    const size = resized(
      panel,
      action === "resize" && !vertical ? delta : 0,
      action === "resize" && vertical ? delta : 0,
    );
    const next = apply(current, from, to, size);
    if (next === current) return;
    change(next);
    requestAnimationFrame(() => {
      animate(cards, before);
      grid
        .querySelector<HTMLElement>(
          `[data-panel="${CSS.escape(panel.id)}"] [data-handle="${action}"]`,
        )
        ?.focus();
    });
  }

  function start(
    event: PointerEvent,
    panel: Panel,
    action: Action,
    preview: (size?: Size) => void,
  ) {
    if (cancel || !event.isPrimary || event.button !== 0) return;
    const handle = event.currentTarget as HTMLElement;
    const grid = handle.closest<HTMLElement>("[data-panel-grid]");
    if (!grid) return;
    const current = board();
    const cards = Array.from(grid.querySelectorAll<HTMLElement>("[data-panel]"));
    const from = current.panels.indexOf(panel);
    const card = cards[from];
    if (!card) return;
    const boxes = positions(cards);
    const origin = boxes[from];
    if (!origin) return;
    const root = grid.getBoundingClientRect();
    const css = getComputedStyle(grid);
    const column =
      css.display === "grid"
        ? (root.width + Number(css.columnGap.replace("px", ""))) / 12
        : Infinity;
    const { pointerId, clientX, clientY } = event;
    const controller = new AbortController();
    const { signal } = controller;
    let x = clientX;
    let y = clientY;
    let to = from;
    let frame = 0;
    let size = resized(panel, 0, 0);
    let active = false;
    const moving = action === "move";
    const scroller = grid.closest("main");
    grid.setPointerCapture(pointerId);
    const update = () => {
      frame = 0;
      const bounds = grid.getBoundingClientRect();
      const dx = x - clientX + root.left - bounds.left,
        dy = y - clientY + root.top - bounds.top;
      if (!active && Math.hypot(dx, dy) < 4) return;
      active = true;
      card.dataset.drag = action;
      if (scroller) {
        const viewport = scroller.getBoundingClientRect();
        const speed = y < viewport.top + 48 ? -12 : y > viewport.bottom - 48 ? 12 : 0;
        const previous = scroller.scrollTop;
        if (speed && (speed < 0 || bounds.top + root.height > viewport.bottom || !moving)) {
          scroller.scrollTop += speed;
          if (previous !== scroller.scrollTop) frame = requestAnimationFrame(update);
        }
      }
      if (moving) {
        // Hit-test the original slots, not the neighbors currently sliding under the pointer.
        const target = nearest(boxes, clientX + dx, clientY + dy);
        if (target !== to) {
          const before = positions(cards);
          to = target;
          const order = cards.slice();
          order.splice(from, 1);
          order.splice(to, 0, card);
          order.forEach((item, index) => {
            item.style.order = String(index);
          });
          animate(cards, before, card);
        }
        const left = card.offsetLeft,
          top = card.offsetTop;
        grid.style.setProperty("--slot-x", `${left}px`);
        grid.style.setProperty("--slot-y", `${top}px`);
        grid.style.setProperty("--slot-width", `${origin.width}px`);
        grid.style.setProperty("--slot-height", `${origin.height}px`);
        card.style.transform = `translate(${origin.left + dx - root.left - left}px,${origin.top + dy - root.top - top}px)`;
      } else {
        const next = resized(panel, Math.round(dx / column), Math.round(dy / step));
        if (next.width !== size.width || next.height !== size.height) {
          const before = positions(cards);
          size = next;
          preview(size);
          requestAnimationFrame(() => {
            if (!signal.aborted) animate(cards, before, card);
          });
        }
      }
    };
    const finish = (commit: boolean) => {
      controller.abort();
      cancelAnimationFrame(frame);
      cancel = undefined;
      if (grid.hasPointerCapture(pointerId)) grid.releasePointerCapture(pointerId);
      const before = positions(cards);
      delete card.dataset.drag;
      card.style.transform = "";
      for (const item of cards) item.style.order = "";
      for (const prop of ["x", "y", "width", "height"]) grid.style.removeProperty(`--slot-${prop}`);
      preview();
      if (!active) return;
      if (commit && board() === current) {
        const next = apply(current, from, to, size);
        if (next !== current) change(next);
      }
      requestAnimationFrame(() => animate(cards, before));
    };
    cancel = () => finish(false);
    grid.addEventListener(
      "pointermove",
      (e) => {
        if (e.pointerId !== pointerId) return;
        x = e.clientX;
        y = e.clientY;
        if (!frame) frame = requestAnimationFrame(update);
      },
      { signal },
    );
    grid.addEventListener(
      "pointerup",
      (e) => {
        if (e.pointerId !== pointerId) return;
        x = e.clientX;
        y = e.clientY;
        cancelAnimationFrame(frame);
        update();
        finish(true);
      },
      { signal },
    );
    grid.addEventListener(
      "lostpointercapture",
      (e) => {
        if (e.pointerId === pointerId) finish(false);
      },
      { signal },
    );
    window.addEventListener(
      "keydown",
      (e) => {
        if (e.key === "Escape") finish(false);
      },
      { signal },
    );
    window.addEventListener("blur", cancel, { signal });
  }
  return { start, key };
}
