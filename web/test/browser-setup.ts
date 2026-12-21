import "../src/styles/palette.css";
import "../src/styles/semantic.css";
import "../src/styles/themes.css";
import "../src/styles/density.css";
import "../src/styles/fonts.css";
import "../src/styles/base.css";
import { afterEach, beforeAll, beforeEach, expect } from "vitest";

import { clearToasts } from "../src/ui/Toast";
import { cleanup } from "./render";

// Solid's dev build warns when a component reads a prop or signal where it can never update.
// That is always a bug, so any such warning fails the test that caused it.
const solidWarnings: string[] = [];
// oxlint-disable-next-line no-console -- wraps console.warn to see Solid's warnings
const warn = console.warn.bind(console);
// oxlint-disable-next-line no-console -- wraps console.warn to see Solid's warnings
console.warn = (...args: unknown[]) => {
  const text = args.map(String).join(" ");
  if (text.includes("[STRICT_READ_UNTRACKED] Reactive value")) {
    solidWarnings.push(text);
  }
  warn(...args);
};

beforeAll(async () => {
  await Promise.all([
    document.fonts.load('400 13px "IBM Plex Sans"'),
    document.fonts.load('600 13px "IBM Plex Sans"'),
    document.fonts.load('400 13px "JetBrains Mono"'),
  ]);
});

beforeEach(() => {
  solidWarnings.length = 0;
});

afterEach(() => {
  expect(solidWarnings, "Solid reactivity warnings").toEqual([]);
  cleanup();
  clearToasts();
  localStorage.clear();
  const { dataset } = document.documentElement;
  for (const name of Object.keys(dataset)) {
    delete dataset[name];
  }
});
