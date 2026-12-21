/**
 * The themes and fonts a person can pick. Their colors are in styles/themes.css and their faces
 * in styles/fonts.css, under the same ids. The server stores ids without knowing the list, so an
 * id, once shipped, should keep its meaning.
 */

/** What someone who has not picked a theme sees. */
export const DEFAULT_THEME: ThemeId = "original";

export const UI_FONTS = [
  { id: "plex", label: "IBM Plex Sans" },
  { id: "b612", label: "B612" },
  { id: "atkinson", label: "Atkinson Hyperlegible" },
  { id: "inter", label: "Inter" },
  { id: "source-sans", label: "Source Sans" },
  { id: "public-sans", label: "Public Sans" },
  { id: "figtree", label: "Figtree" },
  { id: "hanken", label: "Hanken Grotesk" },
  { id: "familjen", label: "Familjen Grotesk" },
  { id: "lexend", label: "Lexend" },
  { id: "serif", label: "Source Serif" },
  { id: "system", label: "This device's font" },
] as const;

export const CODE_FONTS = [
  { id: "jetbrains", label: "JetBrains Mono" },
  { id: "b612-mono", label: "B612 Mono" },
  { id: "atkinson-mono", label: "Atkinson Hyperlegible Mono" },
  { id: "plex-mono", label: "IBM Plex Mono" },
  { id: "fira", label: "Fira Code" },
  { id: "source-code", label: "Source Code Pro" },
  { id: "spline-mono", label: "Spline Sans Mono" },
  { id: "inconsolata", label: "Inconsolata" },
  { id: "system", label: "This device's code font" },
] as const;

export type UiFontId = (typeof UI_FONTS)[number]["id"];
export type CodeFontId = (typeof CODE_FONTS)[number]["id"];

/** `ui` and `code` are the fonts a theme comes with. */
const themes = [
  { id: "original", name: "Original", ui: "plex", code: "jetbrains" },
  {
    id: "instrument",
    name: "Instrument",
    ui: "b612",
    code: "plex-mono",
  },
  {
    id: "brass",
    name: "Brass",
    ui: "public-sans",
    code: "plex-mono",
  },
  {
    id: "cockpit",
    name: "Cockpit",
    ui: "b612",
    code: "plex-mono",
  },
  {
    id: "blueprint",
    name: "Blueprint",
    ui: "familjen",
    code: "plex-mono",
  },
  {
    id: "herbarium",
    name: "Herbarium",
    ui: "source-sans",
    code: "source-code",
  },
  {
    id: "agar",
    name: "Agar",
    ui: "figtree",
    code: "spline-mono",
  },
  {
    id: "phosphor",
    name: "Phosphor",
    ui: "plex",
    code: "plex-mono",
  },
  {
    id: "darkroom",
    name: "Darkroom",
    ui: "familjen",
    code: "fira",
  },
  { id: "basalt", name: "Basalt", ui: "inter", code: "jetbrains" },
  {
    id: "glacier",
    name: "Glacier",
    ui: "figtree",
    code: "source-code",
  },
  {
    id: "tidepool",
    name: "Tidepool",
    ui: "hanken",
    code: "spline-mono",
  },
  {
    id: "litmus",
    name: "Litmus",
    ui: "hanken",
    code: "jetbrains",
  },
  {
    id: "stain",
    name: "Stain",
    ui: "atkinson",
    code: "atkinson-mono",
  },
  {
    id: "polarized",
    name: "Polarized",
    ui: "familjen",
    code: "plex-mono",
  },
  {
    id: "contrast",
    name: "High contrast",
    ui: "atkinson",
    code: "atkinson-mono",
  },
] as const satisfies readonly {
  id: string;
  name: string;
  ui: UiFontId;
  code: CodeFontId;
}[];

export type ThemeId = (typeof themes)[number]["id"];

export interface Theme {
  id: ThemeId;
  name: string;
  ui: UiFontId;
  code: CodeFontId;
}

export const THEMES: readonly Theme[] = themes;
