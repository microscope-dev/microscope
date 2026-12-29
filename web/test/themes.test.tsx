import { describe, expect, test } from "vitest";

import { CODE_FONTS, DEFAULT_THEME, THEMES, UI_FONTS } from "../src/appearance/library";

type Rgb = readonly [number, number, number];

const pen = document.createElement("canvas").getContext("2d", { willReadFrequently: true });

/** Any CSS color as linear-light sRGB, through a pixel since themes mix colors in OKLab. */
function linear(color: string): Rgb {
  if (pen === null) {
    throw new Error("no canvas");
  }
  pen.fillStyle = color;
  pen.fillRect(0, 0, 1, 1);
  const [r = 0, g = 0, b = 0] = pen.getImageData(0, 0, 1, 1).data;
  const channel = (value: number) =>
    value / 255 <= 0.04045 ? value / 255 / 12.92 : ((value / 255 + 0.055) / 1.055) ** 2.4;
  return [channel(r), channel(g), channel(b)];
}

const luminance = ([r, g, b]: Rgb) => 0.2126 * r + 0.7152 * g + 0.0722 * b;

function contrast(a: Rgb, b: Rgb): number {
  const [x, y] = [luminance(a), luminance(b)];
  return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05);
}

function oklab([r, g, b]: Rgb): Rgb {
  const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
  const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
  const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
  return [
    0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s,
    1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s,
    0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s,
  ];
}

/** Red-green color blindness, from Machado, Oliveira and Fernandes (2009) at full severity. */
const DEUTAN = [
  0.367322, 0.860646, -0.227968, 0.280085, 0.672501, 0.047413, -0.01182, 0.04294, 0.968881,
];
const PROTAN = [
  0.152286, 1.052583, -0.204868, 0.114503, 0.786281, 0.099216, -0.003882, -0.048116, 1.051998,
];

function seenBy(matrix: readonly number[], [r, g, b]: Rgb): Rgb {
  const row = (at: number) =>
    Math.min(
      1,
      Math.max(0, (matrix[at] ?? 0) * r + (matrix[at + 1] ?? 0) * g + (matrix[at + 2] ?? 0) * b),
    );
  return [row(0), row(3), row(6)];
}

function distance(a: Rgb, b: Rgb): number {
  const [x, y] = [oklab(a), oklab(b)];
  return Math.hypot(x[0] - y[0], x[1] - y[1], x[2] - y[2]);
}

/** Reads tokens as <html data-theme data-mode> would show them, in or out of the sidebar. */
function reader(theme: string, mode: string) {
  const root = document.documentElement;
  root.dataset.theme = theme;
  root.dataset.mode = mode;
  return (token: string, sidebar = false): Rgb => {
    const probe = document.createElement("span");
    const parent = document.createElement("div");
    if (sidebar) {
      parent.dataset.sidebar = "";
    }
    probe.style.color = `var(${token}, magenta)`;
    parent.append(probe);
    document.body.append(parent);
    const { color } = getComputedStyle(probe);
    parent.remove();
    expect(color, `${token} is not set`).not.toBe("rgb(255, 0, 255)");
    return linear(color);
  };
}

const GROUNDS = ["canvas", "surface", "sunken", "elevated", "hover", "selected"].map(
  (name) => `--bg-${name}`,
);
const TEXT = [
  "--ink-primary",
  "--ink-muted",
  "--ink-subtle",
  "--accent",
  "--status-ok",
  "--status-warn",
  "--status-err",
];
const SYNTAX = ["keyword", "string", "number", "type", "function"].map(
  (name) => `--syntax-${name}`,
);

/** Every pair of colors that text is drawn in, as [text, ground, in the sidebar]. */
const PAIRS: readonly (readonly [string, string, boolean])[] = [
  ...TEXT.flatMap((text) => GROUNDS.map((ground) => [text, ground, false] as const)),
  ...SYNTAX.flatMap((text) =>
    ["--bg-canvas", "--bg-surface", "--bg-sunken"].map((ground) => [text, ground, false] as const),
  ),
  ...["ok", "warn", "err"].map(
    (name) => [`--status-${name}`, `--status-${name}-bg`, false] as const,
  ),
  ["--accent-fg", "--accent", false],
  ["--action-fg", "--action", false],
  ...["--ink-primary", "--ink-muted", "--ink-subtle", "--accent"].flatMap((text) =>
    ["--bg-surface", "--bg-sunken", "--bg-hover", "--accent-soft"].map(
      (ground) => [text, ground, true] as const,
    ),
  ),
];

const LOOKS = THEMES.flatMap(({ id }) =>
  (["light", "dark"] as const).map((mode) => ({ id, mode })),
);

describe("the theme library", () => {
  test.for(LOOKS)("$id is readable in $mode", ({ id, mode }) => {
    const read = reader(id, mode);
    const least = (text: string) => (id === "contrast" && !text.startsWith("--syntax-") ? 7 : 4.5);
    const low = PAIRS.map(([text, ground, sidebar]) => ({
      text,
      pair: `${text} on ${ground}${sidebar ? " in the sidebar" : ""}`,
      ratio: contrast(read(text, sidebar), read(ground, sidebar)),
    })).filter(({ text, ratio }) => ratio < least(text));
    expect(low.map(({ pair, ratio }) => `${pair}: ${ratio.toFixed(2)}`)).toEqual([]);
  });

  test.for(LOOKS)("$id sets disabled text apart from live text in $mode", ({ id, mode }) => {
    const read = reader(id, mode);
    for (const sidebar of [false, true]) {
      const on = (text: string) => contrast(read(text, sidebar), read("--bg-surface", sidebar));
      expect(on("--ink-disabled")).toBeGreaterThan(1.8);
      expect(on("--ink-disabled")).toBeLessThan(on("--ink-primary") / 2);
    }
  });

  test.for(LOOKS)("$id shows plain text in the sidebar in $mode", ({ id, mode }) => {
    const read = reader(id, mode);
    const bar = document.createElement("header");
    bar.dataset.sidebar = "";
    document.body.append(bar);
    const { color } = getComputedStyle(bar);
    bar.remove();
    expect(contrast(linear(color), read("--bg-surface", true))).toBeGreaterThan(4.5);
  });

  test.for(LOOKS)("$id keeps errors apart from other data in $mode", ({ id, mode }) => {
    const read = reader(id, mode);
    const [data, error] = [read("--accent"), read("--status-err")];
    expect(distance(data, error)).toBeGreaterThan(0.15);
    for (const matrix of [DEUTAN, PROTAN]) {
      expect(distance(seenBy(matrix, data), seenBy(matrix, error))).toBeGreaterThan(0.07);
    }
  });

  test.for(LOOKS)(
    "$id tells services apart from each other and errors in $mode",
    ({ id, mode }) => {
      const read = reader(id, mode);
      const colors = [0, 1, 2, 3, 4, 5, 6].map((n) => ({
        name: `--service-${n}`,
        color: read(`--service-${n}`),
      }));
      const [error, ink] = [read("--status-err"), read("--service-ink")];
      for (const [i, { name, color }] of colors.entries()) {
        for (const other of colors.slice(i + 1)) {
          expect(distance(color, other.color), `${name} and ${other.name}`).toBeGreaterThan(0.1);
        }
        for (const ground of ["--bg-canvas", "--bg-surface"]) {
          expect(contrast(color, read(ground)), `${name} on ${ground}`).toBeGreaterThan(3);
        }
        expect(contrast(ink, color), `text on ${name}`).toBeGreaterThan(4.5);
        expect(distance(color, error), `${name} and errors`).toBeGreaterThan(0.1);
        for (const matrix of [DEUTAN, PROTAN]) {
          const seen = distance(seenBy(matrix, color), seenBy(matrix, error));
          expect(seen, `${name} and errors to the color blind`).toBeGreaterThan(0.045);
        }
      }
    },
  );

  test("the list and the stylesheet name the same themes and fonts", () => {
    const css = [...document.styleSheets]
      .flatMap((sheet) => Array.from(sheet.cssRules, (rule) => rule.cssText))
      .join("\n");
    const styled = (attribute: string) =>
      new Set([...css.matchAll(new RegExp(`\\[${attribute}="([^"]+)"\\]`, "gu"))].map((m) => m[1]));
    const listed = (list: readonly { id: string }[]) => new Set(list.map(({ id }) => id));

    expect(styled("data-theme")).toEqual(listed(THEMES));
    expect(styled("data-ui-font")).toEqual(listed(UI_FONTS));
    expect(styled("data-code-font")).toEqual(listed(CODE_FONTS));
    // The server accepts only ids like these.
    for (const id of [...listed(THEMES), ...listed(UI_FONTS), ...listed(CODE_FONTS)]) {
      expect(id).toMatch(/^[a-z0-9-]{1,32}$/u);
    }
    expect(listed(THEMES)).toContain(DEFAULT_THEME);
  });

  test("every font's files load", async () => {
    const faces = [...document.fonts];
    await Promise.all(faces.map((face) => face.load()));
    const families = new Set(faces.map((face) => face.family.replaceAll('"', "")));
    const { dataset, style } = document.documentElement;
    for (const [attribute, token, list] of [
      ["uiFont", "--font-sans", UI_FONTS],
      ["codeFont", "--font-mono", CODE_FONTS],
    ] as const) {
      for (const { id } of list.filter((font) => font.id !== "system")) {
        dataset[attribute] = id;
        const first = getComputedStyle(document.documentElement)
          .getPropertyValue(token)
          .split(",")[0];
        expect(families).toContain(first?.trim().replaceAll('"', ""));
      }
    }
    expect(style.length).toBe(0);
  });
});
