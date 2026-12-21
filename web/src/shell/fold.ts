import { createSignal } from "solid-js";

// Kept in this browser rather than the account, since it depends on the screen.
const KEY = "microscope-sidebar";

function cached(): boolean {
  try {
    return localStorage.getItem(KEY) === "folded";
  } catch {
    // Storage can be disabled; the sidebar starts open.
    return false;
  }
}

const [folded, setSignal] = createSignal(cached());

/** Whether the sidebar is folded to a strip of icons. */
export { folded };

export function setFolded(next: boolean): void {
  try {
    localStorage.setItem(KEY, next ? "folded" : "open");
  } catch {
    // Storage can be disabled; the choice lasts for this page only.
  }
  setSignal(next);
}

/** Whether a key press asks to fold the sidebar: a plain [ outside text and dialogs. */
export function isFoldKey(event: KeyboardEvent): boolean {
  // Some keyboards type [ with AltGr, which Windows reports as Ctrl+Alt.
  const shortcut = event.metaKey || (event.ctrlKey && !event.altKey);
  if (event.key !== "[" || shortcut || event.defaultPrevented) {
    return false;
  }
  const at = event.target instanceof Element ? event.target : null;
  return (
    !at?.closest("input, textarea, select, [contenteditable]:not([contenteditable='false'])") &&
    document.querySelector("dialog[open]") === null
  );
}
