const FOCUSABLE = [
  "a[href]",
  "button:not(:disabled)",
  "input:not(:disabled)",
  "select:not(:disabled)",
  "textarea:not(:disabled)",
  "[tabindex]:not([tabindex='-1'])",
].join(",");

export function focusables(root: Element): HTMLElement[] {
  return [...root.querySelectorAll<HTMLElement>(FOCUSABLE)].filter(
    (element) => !element.closest("[inert]") && element.getClientRects().length > 0,
  );
}

/** Keeps Tab and Shift+Tab cycling inside `root`. Returns true when it moved focus. */
export function trapTab(event: KeyboardEvent, root: Element): boolean {
  if (event.key !== "Tab") {
    return false;
  }
  const items = focusables(root);
  const first = items[0];
  const last = items.at(-1);
  if (!first || !last) {
    event.preventDefault();
    return true;
  }
  const active = document.activeElement;
  const outside = !(active instanceof Node) || !root.contains(active);
  if (event.shiftKey && (active === first || outside)) {
    event.preventDefault();
    last.focus();
    return true;
  }
  if (!event.shiftKey && (active === last || outside)) {
    event.preventDefault();
    first.focus();
    return true;
  }
  return false;
}

export type Placement = "bottom-start" | "bottom-end" | "top-start";

const GAP = 4;
const EDGE = 8;

/**
 * Places a fixed-position element under its anchor, or over it. It needs no measurement of the element, so
 * it runs before a popover is shown, and the max sizes keep it inside the viewport.
 */
export function place(floating: HTMLElement, anchor: Element, placement: Placement): void {
  const target = anchor.getBoundingClientRect();
  const viewportW = document.documentElement.clientWidth;
  const viewportH = document.documentElement.clientHeight;
  if (placement === "top-start") {
    const bottom = Math.round(viewportH - target.top + GAP);
    floating.style.top = "auto";
    floating.style.bottom = `${bottom}px`;
    floating.style.maxHeight = `${Math.max(viewportH - bottom - EDGE, 120)}px`;
  } else {
    const top = Math.round(target.bottom + GAP);
    floating.style.top = `${top}px`;
    floating.style.bottom = "auto";
    floating.style.maxHeight = `${Math.max(viewportH - top - EDGE, 120)}px`;
  }

  if (placement === "bottom-end") {
    const right = Math.round(Math.max(viewportW - target.right, EDGE));
    floating.style.right = `${right}px`;
    floating.style.left = "auto";
    floating.style.maxWidth = `${viewportW - right - EDGE}px`;
  } else {
    // Leave room for the panels' 200px minimum width before the right edge.
    const left = Math.round(Math.min(Math.max(target.left, EDGE), viewportW - EDGE - 200));
    floating.style.left = `${left}px`;
    floating.style.right = "auto";
    floating.style.maxWidth = `${viewportW - left - EDGE}px`;
  }
}

/** Solid's JSX types want ARIA booleans as the strings "true" and "false". */
export const aria = (value: boolean): "true" | "false" => (value ? "true" : "false");

let next = 0;

export function uniqueId(prefix: string): string {
  next += 1;
  return `${prefix}-${next}`;
}
