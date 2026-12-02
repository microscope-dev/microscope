import { For } from "solid-js";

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
import { AccountFrame, Section } from "./Frame";

import styles from "./account.module.css";

/** A set of radio buttons that saves the choice as soon as it changes. */
function Choices<T extends string>(props: {
  legend: string;
  options: readonly { value: T; label: string }[];
  chosen: T;
  onChoose: (value: T) => void;
}) {
  const name = uniqueId("choice");
  return (
    <fieldset class={styles.choices}>
      <legend>{props.legend}</legend>
      <For each={props.options}>
        {(option) => (
          <label class={styles.choice}>
            <input
              type="radio"
              name={name}
              value={option.value}
              checked={props.chosen === option.value}
              onChange={() => props.onChoose(option.value)}
            />
            {option.label}
          </label>
        )}
      </For>
    </fieldset>
  );
}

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

/** /app/account/preferences. Choices live in this browser and apply at once. */
export function Preferences() {
  return (
    <AccountFrame title="Preferences">
      <Section title="Appearance">
        <p class={styles.muted}>These apply to this browser.</p>
        <Choices
          legend="Theme"
          options={THEMES.map((value) => ({ value, label: THEME_LABELS[value] }))}
          chosen={theme()}
          onChoose={setTheme}
        />
        <Choices
          legend="Density"
          options={DENSITIES.map((value) => ({ value, label: DENSITY_LABELS[value] }))}
          chosen={density()}
          onChoose={setDensity}
        />
      </Section>
      <Section title="Profiler">
        <Choices
          legend="Show weights as"
          options={PROFILER_UNITS.map((value) => ({ value, label: UNIT_LABELS[value] }))}
          chosen={profilerUnits()}
          onChoose={setProfilerUnits}
        />
      </Section>
    </AccountFrame>
  );
}
