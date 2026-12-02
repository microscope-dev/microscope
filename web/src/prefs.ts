import { createSignal } from "solid-js";

export const THEMES = ["system", "light", "dark"] as const;
export type Theme = (typeof THEMES)[number];

export const DENSITIES = ["compact", "comfortable"] as const;
export type Density = (typeof DENSITIES)[number];

const THEME_KEY = "microscope-theme";
const DENSITY_KEY = "microscope-density";

function read<T extends string>(key: string, allowed: readonly T[], fallback: T): T {
  let stored: string | null = null;
  try {
    stored = localStorage.getItem(key);
  } catch {
    // Storage can be disabled; the default is fine.
  }
  return allowed.find((value) => value === stored) ?? fallback;
}

function write(key: string, value: string): void {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Storage can be disabled; the choice lasts for this page only.
  }
}

// Plain values are the source of truth for <html>; signals only notify the UI, since a
// Solid 2 signal read right after a write still returns the old value until the next flush.
const chosen = {
  theme: read(THEME_KEY, THEMES, "system"),
  density: read(DENSITY_KEY, DENSITIES, "compact"),
};
const [theme, setThemeSignal] = createSignal<Theme>(chosen.theme);
const [density, setDensitySignal] = createSignal<Density>(chosen.density);

export { density, theme };

/** Puts the preferences on <html>, where the CSS token layers read them. */
export function applyPrefs(): void {
  const root = document.documentElement;
  if (chosen.theme === "system") {
    delete root.dataset.theme;
  } else {
    root.dataset.theme = chosen.theme;
  }
  root.dataset.density = chosen.density;
}

export function setTheme(next: Theme): void {
  chosen.theme = next;
  write(THEME_KEY, next);
  setThemeSignal(next);
  applyPrefs();
}

export function setDensity(next: Density): void {
  chosen.density = next;
  write(DENSITY_KEY, next);
  setDensitySignal(next);
  applyPrefs();
}

export const PROFILER_UNITS = ["percent", "samples", "time"] as const;
export type ProfilerUnits = (typeof PROFILER_UNITS)[number];

const UNITS_KEY = "microscope-profiler-units";

const [profilerUnits, setUnitsSignal] = createSignal<ProfilerUnits>(
  read(UNITS_KEY, PROFILER_UNITS, "percent"),
);

/** How profiler views show weights until a view picks otherwise. */
export { profilerUnits };

export function setProfilerUnits(next: ProfilerUnits): void {
  write(UNITS_KEY, next);
  setUnitsSignal(next);
}
