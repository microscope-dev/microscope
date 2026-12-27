import { For, Show } from "solid-js";

import type { Control } from "./protocol";

import styles from "./controls.module.css";

export type ControlValues = Record<string, number | boolean | string>;

function tidy(v: number): string {
  return Number.isFinite(v) ? String(Number(v.toPrecision(4))) : String(v);
}

/**
 * Deduplicates controls requested across one or more sibling visualizers by name,
 * preserving first-seen order.
 */
export function mergeControls(lists: readonly (readonly Control[])[]): Control[] {
  const seen = new Map<string, Control>();
  for (const list of lists) {
    for (const control of list) {
      if (!seen.has(control.name)) {
        seen.set(control.name, control);
      }
    }
  }
  return [...seen.values()];
}

/**
 * Host-rendered interactive controls requested by Wasm visualizers (`ctx.slider`,
 * `ctx.toggle`, `ctx.choice`). Stays visible even when a draw returns an error so
 * the user can drag a slider back into a valid range.
 */
export function VisualControls(props: {
  controls: readonly Control[];
  onChange: (name: string, value: number | boolean | string) => void;
}) {
  return (
    <Show when={props.controls.length > 0}>
      <div class={styles.bar} role="group" aria-label="Visualizer controls">
        <For each={props.controls}>
          {(control) => {
            if (control.kind === "toggle") {
              return (
                <label class={`${styles.control ?? ""} ${styles.toggle ?? ""}`}>
                  <input
                    type="checkbox"
                    checked={control.now}
                    onChange={(event) => props.onChange(control.name, event.currentTarget.checked)}
                  />
                  <span>{control.name}</span>
                </label>
              );
            }
            if (control.kind === "choice") {
              return (
                <fieldset class={`${styles.control ?? ""} ${styles.choice ?? ""}`}>
                  <legend>{control.name}</legend>
                  <div class={styles.set}>
                    <For each={control.options}>
                      {(option) => (
                        <button
                          type="button"
                          aria-pressed={option === control.now ? "true" : "false"}
                          onClick={() => props.onChange(control.name, option)}
                        >
                          {option}
                        </button>
                      )}
                    </For>
                  </div>
                </fieldset>
              );
            }
            return (
              <label class={`${styles.control ?? ""} ${styles.slider ?? ""}`}>
                <span>{control.name}</span>
                <input
                  type="range"
                  min={control.least}
                  max={control.most}
                  step="any"
                  value={control.now}
                  onInput={(event) =>
                    props.onChange(control.name, Number(event.currentTarget.value))
                  }
                />
                <output>{tidy(control.now)}</output>
              </label>
            );
          }}
        </For>
      </div>
    </Show>
  );
}
