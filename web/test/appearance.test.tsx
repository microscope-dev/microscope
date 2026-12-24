import { assert, jsonValue, property } from "fast-check";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { page, userEvent } from "vitest/browser";

import { parsePreferences } from "../src/account/api";
import { PreferenceSections } from "../src/account/Preferences";
import { chartColors } from "../src/charts/theme";
import { applyPrefs, parsePrefs, prefs, setPrefs } from "../src/prefs";
import { act, expectAccessible, render } from "./render";

const DEFAULTS = parsePrefs(null);
const { dataset } = document.documentElement;

beforeEach(() => act(() => setPrefs(DEFAULTS)));

afterEach(() => {
  vi.unstubAllGlobals();
  act(() => setPrefs(DEFAULTS));
});

/** A server that keeps preferences as services does, and logs each patch. */
function server(stored: Record<string, unknown> = {}) {
  const saved: Record<string, unknown> = {
    mode: "system",
    density: "compact",
    theme: "default",
    ui_font: "theme",
    code_font: "theme",
    ...stored,
  };
  const patches: unknown[] = [];
  const state = { failing: false };
  vi.stubGlobal("fetch", (_: unknown, init?: RequestInit) => {
    if (init?.method === "PATCH") {
      const patch = JSON.parse(String(init.body)) as Record<string, unknown>;
      patches.push(patch);
      if (state.failing) {
        return Promise.resolve(Response.json({ error: "database busy" }, { status: 503 }));
      }
      Object.assign(saved, patch);
    }
    return Promise.resolve(Response.json(saved));
  });
  return { patches, saved, state };
}

describe("preferences", () => {
  test("a theme brings its fonts, and a chosen font outlasts the theme", () => {
    applyPrefs();
    expect(dataset).toMatchObject({
      theme: "microscope",
      uiFont: "dm-sans",
      codeFont: "plex-mono",
    });

    act(() => setPrefs({ theme: "tidepool" }));
    expect(dataset).toMatchObject({ theme: "tidepool", uiFont: "hanken", codeFont: "spline-mono" });

    act(() => setPrefs({ codeFont: "fira" }));
    act(() => setPrefs({ theme: "stain" }));
    expect(dataset).toMatchObject({ theme: "stain", uiFont: "atkinson", codeFont: "fira" });
  });

  test("a value this version does not know reads as its default", () => {
    const found = parsePreferences({
      mode: "dark",
      density: "compact",
      theme: "from-the-future",
      ui_font: "lexend",
      code_font: "gone",
    });
    expect(found).toEqual({
      ...DEFAULTS,
      mode: "dark",
      uiFont: "lexend",
    });
  });

  test("anything in the cache parses, and parsing again changes nothing", () => {
    assert(
      property(jsonValue(), (value) => {
        const once = parsePrefs(value);
        expect(parsePrefs(JSON.parse(JSON.stringify(once)))).toEqual(once);
      }),
    );
  });

  test("canvas charts pick up a new theme's colors", () => {
    const before = chartColors().accent;
    act(() => setPrefs({ theme: "tidepool" }));
    return expect.poll(() => chartColors().accent).not.toBe(before);
  });
});

describe("the account's Appearance section", () => {
  test("shows what the account has saved", async () => {
    server({ mode: "dark", theme: "brass", code_font: "fira" });
    render(() => <PreferenceSections />);
    await expect.element(page.getByRole("radio", { name: "Brass" })).toBeChecked();
    await expect.element(page.getByLabelText("Mode")).toHaveValue("dark");
    await expect.element(page.getByLabelText("Code font")).toHaveValue("fira");
    expect(dataset).toMatchObject({ theme: "brass", mode: "dark", codeFont: "fira" });
  });

  test("applies and saves each choice on its own", async () => {
    const { patches } = server();
    render(() => <PreferenceSections />);
    await userEvent.click(page.getByText("Blueprint", { exact: true }));
    await expect.element(page.getByRole("status")).toHaveTextContent("Saved");
    expect(dataset.theme).toBe("blueprint");
    await userEvent.selectOptions(page.getByLabelText("Interface font"), "lexend");
    await expect.poll(() => patches.length).toBe(2);
    await expect.poll(() => patches).toEqual([{ theme: "blueprint" }, { ui_font: "lexend" }]);
    expect(dataset).toMatchObject({ uiFont: "lexend" });
  });

  test("puts the old choice back when saving fails", async () => {
    const { state } = server({ theme: "agar" });
    render(() => <PreferenceSections />);
    await expect.element(page.getByRole("radio", { name: "Agar" })).toBeChecked();
    state.failing = true;
    await userEvent.click(page.getByText("Litmus", { exact: true }));
    await expect.element(page.getByRole("alert")).toHaveTextContent("Database busy.");
    await expect.element(page.getByRole("radio", { name: "Agar" })).toBeChecked();
    expect(prefs().theme).toBe("agar");
    expect(dataset.theme).toBe("agar");
  });

  test("arrow keys move through the themes", async () => {
    server();
    render(() => <PreferenceSections />);
    (page.getByRole("radio", { name: "Microscope" }).element() as HTMLElement).focus();
    await userEvent.keyboard("{ArrowRight}");
    await expect.poll(() => dataset.theme).toBe("instrument");
  });

  test("is accessible in both modes", async () => {
    server({ theme: "microscope" });
    render(() => (
      <main>
        <PreferenceSections />
      </main>
    ));
    await expect.element(page.getByRole("radio", { name: "Microscope" })).toBeChecked();
    for (const mode of ["light", "dark"] as const) {
      act(() => setPrefs({ mode }));
      await expectAccessible();
    }
  });
});
