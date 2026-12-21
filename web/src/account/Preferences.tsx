import { createSignal, onCleanup, onSettled } from "solid-js";

import { Appearance } from "../appearance/Appearance";
import { errorMessage } from "../auth/errors";
import { FormError } from "../auth/forms";
import { type Prefs, prefs, setPrefs } from "../prefs";
import { fetchPreferences, savePreferences } from "./api";
import { Section } from "./Frame";

/** Appearance and display preferences, saved to the account. */
export function PreferenceSections() {
  const [saved, setSaved] = createSignal<keyof Prefs | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let seq = 0;

  onCleanup(() => clearTimeout(timer));

  onSettled(() => {
    void (async () => {
      try {
        const found = await fetchPreferences();
        // A choice made while this was loading is newer than its answer.
        if (seq === 0) {
          setPrefs(found);
        }
      } catch {
        // The browser's copy stays in use if the server cannot be reached.
      }
    })();
  });

  const change = (patch: Partial<Prefs>) => {
    seq += 1;
    const mine = seq;
    const before = prefs();
    setError(null);
    setPrefs(patch);
    void (async () => {
      try {
        const confirmed = await savePreferences(patch);
        if (mine === seq) {
          setPrefs(confirmed);
          clearTimeout(timer);
          setSaved((Object.keys(patch)[0] as keyof Prefs | undefined) ?? null);
          timer = setTimeout(() => setSaved(null), 2500);
        }
      } catch (failure: unknown) {
        if (mine === seq) {
          setPrefs(before);
          setSaved(null);
          setError(errorMessage(failure));
        }
      }
    })();
  };

  return (
    <Section title="Appearance">
      <Appearance onChange={change} saved={saved()} />
      <FormError error={error()} />
    </Section>
  );
}
