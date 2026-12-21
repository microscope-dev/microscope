import type { JSX } from "@solidjs/web";
import { For, Show } from "solid-js";

import { DENSITIES, type Density, type Mode, MODES, type Prefs, prefs, themeOf } from "../prefs";
import { uniqueId } from "../ui/focus";
import { CODE_FONTS, THEMES, UI_FONTS } from "./library";

import styles from "./Appearance.module.css";

const MODE_LABELS: Record<Mode, string> = {
  system: "Match the system",
  light: "Light",
  dark: "Dark",
};

const DENSITY_LABELS: Record<Density, string> = {
  compact: "Compact",
  comfortable: "Comfortable",
};

const BARS = [9, 14, 12, 18, 16, 20, 13];

/** A small page in a theme's own colors. The tokens come from the theme's CSS block. */
function Preview(props: { theme: string; mode: "light" | "dark" }) {
  return (
    <svg
      class={styles.preview}
      data-theme={props.theme}
      data-mode={props.mode}
      viewBox="0 0 90 60"
      preserveAspectRatio="none"
      aria-hidden="true"
    >
      <path class={styles.canvas} d="M0 0h90v60H0z" />
      <path class={styles.bar} d="M0 0h14v60H0z" />
      <path class={styles.panel} d="M20 20h64v34H20z" />
      <path class={styles.ink} d="M20 9h26v4H20z" />
      <path class={styles.action} d="M68 7h16v8H68z" />
      <For each={BARS}>
        {(height, at) => (
          <path
            class={at() === 5 ? styles.error : styles.data}
            d={`M${25 + at() * 8} ${50 - height}h5v${height}h-5z`}
          />
        )}
      </For>
    </svg>
  );
}

function Row(props: { label: string; saved: boolean; children: (id: string) => JSX.Element }) {
  const id = uniqueId("pref");
  return (
    <div class={styles.row}>
      <label for={id}>{props.label}</label>
      <div class={styles.control}>
        {props.children(id)}
        <Show when={props.saved}>
          <Saved />
        </Show>
      </div>
    </div>
  );
}

function Saved() {
  return (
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
  );
}

function Choice<T extends string>(props: {
  label: string;
  options: readonly { value: T; label: string }[];
  value: T;
  saved: boolean;
  onChange: (value: T) => void;
}) {
  return (
    <Row label={props.label} saved={props.saved}>
      {(id) => (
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
      )}
    </Row>
  );
}

const theme = () => themeOf(prefs());

const fontOptions = <T extends string>(list: readonly { id: T; label: string }[], own: T) => [
  { value: "theme" as const, label: `Theme's font (${list.find((f) => f.id === own)?.label})` },
  ...list.map(({ id, label }) => ({ value: id, label })),
];

/** Every appearance choice. Whoever shows it decides where a change is kept. */
export function Appearance(props: {
  onChange: (patch: Partial<Prefs>) => void;
  /** The choice that was just saved, for a brief confirmation beside it. */
  saved?: keyof Prefs | null;
}) {
  const group = uniqueId("theme");

  return (
    <div class={styles.appearance}>
      <fieldset class={styles.themes}>
        <legend>
          Theme
          <Show when={props.saved === "theme"}>
            <Saved />
          </Show>
        </legend>
        <div class={styles.grid}>
          <For each={THEMES}>
            {(each) => (
              <label class={styles.card}>
                <input
                  type="radio"
                  class="visually-hidden"
                  name={group}
                  value={each.id}
                  aria-label={each.name}
                  checked={theme().id === each.id}
                  onChange={() => props.onChange({ theme: each.id })}
                />
                <span class={styles.previews}>
                  <Preview theme={each.id} mode="light" />
                  <Preview theme={each.id} mode="dark" />
                </span>
                <span class={styles.name}>{each.name}</span>
              </label>
            )}
          </For>
        </div>
      </fieldset>
      <Choice
        label="Mode"
        options={MODES.map((value) => ({ value, label: MODE_LABELS[value] }))}
        value={prefs().mode}
        saved={props.saved === "mode"}
        onChange={(mode) => props.onChange({ mode })}
      />
      <Choice
        label="Interface font"
        options={fontOptions(UI_FONTS, theme().ui)}
        value={prefs().uiFont}
        saved={props.saved === "uiFont"}
        onChange={(uiFont) => props.onChange({ uiFont })}
      />
      <Choice
        label="Code font"
        options={fontOptions(CODE_FONTS, theme().code)}
        value={prefs().codeFont}
        saved={props.saved === "codeFont"}
        onChange={(codeFont) => props.onChange({ codeFont })}
      />
      <Choice
        label="Density"
        options={DENSITIES.map((value) => ({ value, label: DENSITY_LABELS[value] }))}
        value={prefs().density}
        saved={props.saved === "density"}
        onChange={(density) => props.onChange({ density })}
      />
    </div>
  );
}
