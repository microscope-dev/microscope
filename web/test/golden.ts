import { type Mode, setPrefs } from "../src/prefs";

/** Goldens draw in one named theme, so changing the default theme leaves them alone. */
export async function goldenLook(mode: Mode): Promise<void> {
  setPrefs({ mode, theme: "instrument" });
  await Promise.all(
    ["400 11px 'B612'", "600 11px 'B612'", "400 11px 'IBM Plex Mono'"].map((font) =>
      document.fonts.load(font),
    ),
  );
}
