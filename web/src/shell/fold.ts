import { createSignal } from "solid-js";

import { plainKey } from "../ui/keys";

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

let saved = cached();
const [folded, setSignal] = createSignal(saved);

/** Whether the sidebar is folded to a strip of icons. */
export { folded };

export function setFolded(next: boolean): void {
  saved = next;
  try {
    localStorage.setItem(KEY, next ? "folded" : "open");
  } catch {
    // Storage can be disabled; the choice lasts for this session only.
  }
  setSignal(next);
}

/** Sets the sidebar fold state for the current view without changing the saved preference. */
export function setFoldedTransient(next: boolean): void {
  setSignal(next);
}

/** Restores the sidebar fold state from the user's saved preference. */
export function restoreFolded(): void {
  setSignal(saved);
}

/** Whether a key press asks to fold the sidebar. */
export const isFoldKey = (event: KeyboardEvent): boolean => plainKey(event) === "[";
