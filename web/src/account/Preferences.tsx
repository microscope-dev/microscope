import { createSignal, For, onCleanup, onSettled, Show } from "solid-js";

import { FormError } from "../auth/forms";
import {
  DENSITIES,
  type Density,
  density,
  PROFILER_UNITS,
  type ProfilerUnits,
  profilerUnits,
  setDensity,
  setProfilerUnits,
  setTheme,
  type Theme,
  theme,
  THEMES,
} from "../prefs";
import { uniqueId } from "../ui/focus";
import { fetchPreferences, savePreferences, type UserPreferences } from "./api";
import { Section } from "./Frame";

import styles from "./account.module.css";

const THEME_LABELS: Record<Theme, string> = {
  system: "Match the system",
  light: "Light",
  dark: "Dark",
};

const DENSITY_LABELS: Record<Density, string> = {
  compact: "Compact",
  comfortable: "Comfortable",
};

const UNIT_LABELS: Record<ProfilerUnits, string> = {
  percent: "Percent of total",
  samples: "Sample counts",
  time: "CPU time",
};

type PrefKey = keyof UserPreferences;

/** A single labeled dropdown row with inline save confirmation. */
function PrefSelect<T extends string>(props: {
  label: string;
  options: readonly { value: T; label: string }[];
  value: T;
  saved: boolean;
  onChange: (value: T) => void;
}) {
  const id = uniqueId("pref");
  return (
    <div class={styles.fact}>
      <dt>
        <label for={id}>{props.label}</label>
      </dt>
      <dd class={styles.inline}>
        <select
          id={id}
          class={styles.select}
          value={props.value}
          onChange={(event) => props.onChange(event.currentTarget.value as T)}
        >
          <For each={props.options}>
            {(option) => (
              <option value={option.value} selected={option.value === props.value}>
                {option.label}
              </option>
            )}
          </For>
        </select>
        <Show when={props.saved}>
          <span class={styles.saved} role="status" aria-live="polite">
            <svg width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true">
              <path
                d="M3.5 8.5L6.5 11.5L12.5 4.5"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
                stroke-linejoin="round"
              />
            </svg>
            Saved
          </span>
        </Show>
      </dd>
    </div>
  );
}

/** Appearance and display preferences, persisted to the server. */
export function PreferenceSections() {
  const [savedKey, setSavedKey] = createSignal<PrefKey | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let seq = 0;

  onCleanup(() => {
    if (timer !== undefined) {
      clearTimeout(timer);
    }
  });

  onSettled(() => {
    void (async () => {
      try {
        const prefs = await fetchPreferences();
        setTheme(prefs.theme);
        setDensity(prefs.density);
        setProfilerUnits(prefs.profilerUnits);
      } catch {
        // Local cache remains active if the initial fetch fails.
      }
    })();
  });

  const markSaved = (key: PrefKey) => {
    if (timer !== undefined) {
      clearTimeout(timer);
    }
    setSavedKey(key);
    timer = setTimeout(() => setSavedKey(null), 2500);
  };

  const persist = <K extends PrefKey>(
    key: K,
    next: UserPreferences[K],
    previous: UserPreferences[K],
    apply: (value: UserPreferences[K]) => void,
  ) => {
    seq += 1;
    const mine = seq;
    setError(null);
    apply(next);
    void (async () => {
      try {
        const confirmed = await savePreferences({ [key]: next });
        if (mine === seq) {
          setTheme(confirmed.theme);
          setDensity(confirmed.density);
          setProfilerUnits(confirmed.profilerUnits);
          markSaved(key);
        }
      } catch (failure: unknown) {
        if (mine === seq) {
          apply(previous);
          setSavedKey(null);
          setError(failure instanceof Error ? failure.message : String(failure));
        }
      }
    })();
  };

  return (
    <Section title="Appearance">
      <dl class={styles.facts}>
        <PrefSelect
          label="Theme"
          options={THEMES.map((value) => ({ value, label: THEME_LABELS[value] }))}
          value={theme()}
          saved={savedKey() === "theme"}
          onChange={(next) => persist("theme", next, theme(), setTheme)}
        />
        <PrefSelect
          label="Density"
          options={DENSITIES.map((value) => ({ value, label: DENSITY_LABELS[value] }))}
          value={density()}
          saved={savedKey() === "density"}
          onChange={(next) => persist("density", next, density(), setDensity)}
        />
        <PrefSelect
          label="Show weights as"
          options={PROFILER_UNITS.map((value) => ({ value, label: UNIT_LABELS[value] }))}
          value={profilerUnits()}
          saved={savedKey() === "profilerUnits"}
          onChange={(next) => persist("profilerUnits", next, profilerUnits(), setProfilerUnits)}
        />
      </dl>
      <FormError error={error()} />
    </Section>
  );
}
