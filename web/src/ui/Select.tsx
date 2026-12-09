import { createEffect, For } from "solid-js";

import { aria, uniqueId } from "./focus";

import styles from "./page.module.css";

/** A labelled native select. Native keeps keyboard, phone pickers, and screen readers right. */
export function Select<T extends string>(props: {
  label: string;
  /** Keep the label for assistive technology only, for selects in a row that names them. */
  hideLabel?: boolean;
  value: T;
  options: readonly { value: T; label: string }[];
  disabled?: boolean;
  name?: string;
  onChange?: (value: T) => void;
}) {
  const id = uniqueId("select");
  let select: HTMLSelectElement | undefined;
  // A page that saves a choice disables the select meanwhile. If services refuses it, the value
  // does not change, so nothing else would move the select back off the refused choice.
  createEffect(
    () => ({ value: props.value, disabled: props.disabled ?? false }),
    (now) => {
      if (select && !now.disabled) {
        select.value = now.value;
      }
    },
  );
  return (
    <span class={styles.field}>
      <label for={id} class={props.hideLabel ? styles.hidden : undefined}>
        {props.label}
      </label>
      <select
        ref={(element) => {
          select = element;
        }}
        id={id}
        name={props.name}
        class={styles.select}
        // Not the disabled attribute: that drops keyboard focus while a choice saves.
        aria-disabled={aria(props.disabled ?? false)}
        onChange={(event) => {
          if (props.disabled) {
            event.currentTarget.value = props.value;
            return;
          }
          props.onChange?.(event.currentTarget.value as T);
        }}
      >
        <For each={props.options}>
          {(option) => (
            <option value={option.value} selected={option.value === props.value}>
              {option.label}
            </option>
          )}
        </For>
      </select>
    </span>
  );
}
