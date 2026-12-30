import { getJson, isRecord, sendJson } from "../api";
import { parsePrefs, type Prefs } from "../prefs";

/** Each preference's name on the wire. */
const PREF_FIELDS = {
  mode: "mode",
  density: "density",
  theme: "theme",
  uiFont: "ui_font",
  codeFont: "code_font",
} as const satisfies Record<keyof Prefs, string>;

const PREF_NAMES = Object.keys(PREF_FIELDS) as (keyof Prefs)[];

export function parsePreferences(body: unknown): Prefs {
  if (!isRecord(body)) {
    throw new Error("GET /api/users/me/preferences answered with an unexpected shape");
  }
  return parsePrefs(Object.fromEntries(PREF_NAMES.map((name) => [name, body[PREF_FIELDS[name]]])));
}

export async function fetchPreferences(): Promise<Prefs> {
  return parsePreferences(await getJson("/api/users/me/preferences"));
}

export async function savePreferences(patch: Partial<Prefs>): Promise<Prefs> {
  const wire = Object.fromEntries(
    PREF_NAMES.filter((name) => patch[name] !== undefined).map((name) => [
      PREF_FIELDS[name],
      patch[name],
    ]),
  );
  return parsePreferences(await sendJson("PATCH", "/api/users/me/preferences", wire));
}
