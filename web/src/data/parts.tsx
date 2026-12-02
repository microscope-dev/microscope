import type { JSX } from "@solidjs/web";
import { For } from "solid-js";

import { errorMessage, isStatus } from "../auth/errors";
import { useAction } from "../auth/forms";
import { useOrgIfAny } from "../orgs/Frame";
import { uniqueId } from "../ui/focus";
import { toast } from "../ui/Toast";

import styles from "../orgs/orgs.module.css";

/**
 * useAction for a data tab. A 403 or 404 means this person's role or access changed under the
 * page, so the tab, and the org around it if there is one, load again to show what they can do.
 */
export function useDataAction<A extends unknown[]>(
  reload: () => Promise<void>,
  run: (...args: A) => Promise<void>,
) {
  const org = useOrgIfAny();
  return useAction(async (...args: A) => {
    try {
      await run(...args);
    } catch (error) {
      if (isStatus(error, 403) || isStatus(error, 404)) {
        // The reload may hide the form that failed along with its error, so say it here too.
        toast({ message: `${errorMessage(error)} Your access may have changed.`, tone: "err" });
        void reload();
        void org?.reload();
      }
      throw error;
    }
  });
}

/** A labelled text input whose value the page keeps in a signal. */
export function Input(props: {
  label: string;
  value: string;
  onInput: (value: string) => void;
  type?: "text" | "number";
  min?: number;
  max?: number;
  required?: boolean;
  placeholder?: string;
}) {
  const id = uniqueId("input");
  return (
    <span class={styles.field}>
      <label for={id}>{props.label}</label>
      <input
        id={id}
        class={styles.input}
        type={props.type ?? "text"}
        value={props.value}
        min={props.min}
        max={props.max}
        required={props.required ?? false}
        placeholder={props.placeholder}
        spellcheck={false}
        autocomplete="off"
        onInput={(event) => props.onInput(event.currentTarget.value)}
      />
    </span>
  );
}

/** A set of checkboxes for picking several values. */
export function Checks(props: {
  legend: string;
  options: readonly { value: string; label: string; locked?: boolean }[];
  chosen: readonly string[];
  disabled?: boolean;
  onChange: (chosen: string[]) => void;
}) {
  return (
    <fieldset class={styles.checks}>
      <legend>{props.legend}</legend>
      <For each={props.options}>
        {(option) => (
          <label class={styles.check}>
            <input
              type="checkbox"
              checked={props.chosen.includes(option.value)}
              disabled={(props.disabled ?? false) || (option.locked ?? false)}
              onChange={(event) =>
                props.onChange(
                  event.currentTarget.checked
                    ? [...props.chosen, option.value]
                    : props.chosen.filter((each) => each !== option.value),
                )
              }
            />
            {option.label}
          </label>
        )}
      </For>
    </fieldset>
  );
}

/** Says why someone sees settings they cannot change. */
export function ReadOnly(props: { children: JSX.Element }) {
  return <p class={styles.muted}>{props.children}</p>;
}

const BYTES = ["B", "KB", "MB", "GB", "TB"] as const;

/** A size in decimal units, such as "25 MB". */
export function bytes(count: number): string {
  let value = count;
  let unit = 0;
  while (value >= 1000 && unit < BYTES.length - 1) {
    value /= 1000;
    unit += 1;
  }
  const shown = unit === 0 || value >= 10 ? Math.round(value) : Math.round(value * 10) / 10;
  return `${shown} ${BYTES[unit]}`;
}
