import { createSignal } from "solid-js";

import { isRecord } from "./api";
import {
  CODE_FONTS,
  type CodeFontId,
  DEFAULT_THEME,
  type Theme,
  type ThemeId,
  THEMES,
  UI_FONTS,
  type UiFontId,
} from "./appearance/library";

export const MODES = ["system", "light", "dark"] as const;
export type Mode = (typeof MODES)[number];

export const DENSITIES = ["compact", "comfortable"] as const;
export type Density = (typeof DENSITIES)[number];

export interface Prefs {
  mode: Mode;
  density: Density;
  /** "default" follows DEFAULT_THEME, even when a later version changes it. */
  theme: ThemeId | "default";
  /** "theme" follows the font the theme comes with. */
  uiFont: UiFontId | "theme";
  codeFont: CodeFontId | "theme";
}

const KEY = "microscope-prefs";

const oneOf = <T extends string>(allowed: readonly T[], value: unknown, fallback: T): T =>
  allowed.find((each) => each === value) ?? fallback;

const ids = <T extends string>(list: readonly { id: T }[]): T[] => list.map((each) => each.id);

/**
 * Reads preferences from the cache or the server. A value this version does not know, such as
 * a theme from a newer one, reads as its default instead of failing the rest.
 */
export function parsePrefs(value: unknown): Prefs {
  const found = isRecord(value) ? value : {};
  return {
    mode: oneOf(MODES, found.mode, "system"),
    density: oneOf(DENSITIES, found.density, "compact"),
    theme: oneOf<Prefs["theme"]>(ids(THEMES), found.theme, "default"),
    uiFont: oneOf<Prefs["uiFont"]>(ids(UI_FONTS), found.uiFont, "theme"),
    codeFont: oneOf<Prefs["codeFont"]>(ids(CODE_FONTS), found.codeFont, "theme"),
  };
}

function cached(): unknown {
  try {
    return JSON.parse(localStorage.getItem(KEY) ?? "null");
  } catch {
    // Storage can be disabled or hold junk; the defaults are fine.
    return null;
  }
}

// A plain value is the source of truth for <html>; the signal only notifies the UI, since a
// Solid 2 signal read right after a write still returns the old value until the next flush.
let chosen = parsePrefs(cached());
const [prefs, setSignal] = createSignal<Prefs>(chosen);

export { prefs };

export function themeOf(from: Prefs): Theme {
  const id = from.theme === "default" ? DEFAULT_THEME : from.theme;
  const theme = THEMES.find((each) => each.id === id);
  if (theme === undefined) {
    throw new Error(`no theme named ${id}`);
  }
  return theme;
}

/** Puts the preferences on <html>, where the CSS token layers read them. */
export function applyPrefs(): void {
  const data = document.documentElement.dataset;
  const theme = themeOf(chosen);
  if (chosen.mode === "system") {
    delete data.mode;
  } else {
    data.mode = chosen.mode;
  }
  data.density = chosen.density;
  data.theme = theme.id;
  data.uiFont = chosen.uiFont === "theme" ? theme.ui : chosen.uiFont;
  data.codeFont = chosen.codeFont === "theme" ? theme.code : chosen.codeFont;
}

/** Changes some preferences in this browser. account/api.ts saves them to the account. */
export function setPrefs(patch: Partial<Prefs>): void {
  chosen = { ...chosen, ...patch };
  try {
    localStorage.setItem(KEY, JSON.stringify(chosen));
  } catch {
    // Storage can be disabled; the choice lasts for this page only.
  }
  setSignal(chosen);
  applyPrefs();
}
