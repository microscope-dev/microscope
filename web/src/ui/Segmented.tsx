import { For } from "solid-js";

import { aria } from "./focus";

import styles from "./Segmented.module.css";

/** A few choices side by side, one of them current. */
export function Segmented<T extends string>(props: {
  label: string;
  value: T;
  options: readonly { value: T; label: string }[];
  onChange: (value: T) => void;
  class?: string | undefined;
}) {
  return (
    <div role="group" aria-label={props.label} class={[styles.group, props.class]}>
      <For each={props.options} keyed={(option) => option.value}>
        {(option) => (
          <button
            type="button"
            aria-pressed={aria(option().value === props.value)}
            onClick={() => props.onChange(option().value)}
          >
            {option().label}
          </button>
        )}
      </For>
    </div>
  );
}
