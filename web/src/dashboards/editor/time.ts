import type { JSX } from "@solidjs/web";
import { createContext } from "solid-js";

/** Draws the page's time range control, on pages where the editor may change the time. */
export const EditorTime = createContext<(() => JSX.Element) | null>(null);
