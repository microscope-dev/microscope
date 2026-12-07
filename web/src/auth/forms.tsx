import type { JSX } from "@solidjs/web";
import { createSignal, onSettled, Show } from "solid-js";

import { Button } from "../ui/Button";
import { aria, uniqueId } from "../ui/focus";
import { errorMessage } from "./errors";

import styles from "./forms.module.css";

/** The narrow centered card that every sign-in page sits in. */
export function AuthCard(props: { title: string; children: JSX.Element }) {
  return (
    <div class={styles.card}>
      <h1 class={styles.title}>{props.title}</h1>
      {props.children}
    </div>
  );
}

export interface FieldProps {
  label: string;
  name: string;
  type?: "text" | "email" | "password";
  autocomplete?: string;
  hint?: string;
  value?: string;
  placeholder?: string;
  onInput?: (value: string) => void;
  required?: boolean;
  minLength?: number;
  maxLength?: number;
  pattern?: string;
  inputMode?: "numeric" | "text" | "email";
  autofocus?: boolean;
}

/** A labelled input. Forms read their values with FormData, so inputs keep their own state. */
export function Field(props: FieldProps) {
  const id = uniqueId("field");
  let input: HTMLInputElement | undefined;
  // The autofocus attribute only works on page load, not when a step or a route swaps the form
  // in. Dialogs focus [data-autofocus] themselves when they open.
  onSettled(() => {
    if (props.autofocus && !input?.closest("dialog")) {
      input?.focus();
    }
  });
  return (
    <div class={styles.field}>
      <label for={id}>{props.label}</label>
      <input
        ref={(element) => {
          input = element;
        }}
        id={id}
        name={props.name}
        type={props.type ?? "text"}
        autocomplete={props.autocomplete ?? "off"}
        value={props.value ?? ""}
        placeholder={props.placeholder}
        onInput={props.onInput ? (event) => props.onInput?.(event.currentTarget.value) : undefined}
        required={props.required ?? true}
        minlength={props.minLength}
        maxlength={props.maxLength}
        pattern={props.pattern}
        inputmode={props.inputMode}
        autofocus={props.autofocus}
        data-autofocus={props.autofocus ? "" : undefined}
        aria-describedby={props.hint ? `${id}-hint` : undefined}
        spellcheck={false}
        autocapitalize="off"
      />
      <Show when={props.hint}>
        {(hint) => (
          <p id={`${id}-hint`} class={styles.hint}>
            {hint()}
          </p>
        )}
      </Show>
    </div>
  );
}

/** An error or a notice for the form above it. Errors interrupt; notices wait their turn. */
export function Message(props: { tone: "err" | "ok" | "info"; children: JSX.Element }) {
  return (
    <p
      class={[styles.message, styles[props.tone]]}
      role={props.tone === "err" ? "alert" : "status"}
    >
      {props.children}
    </p>
  );
}

/** A form's last error, kept in a live region that is always there so it is announced. */
export function FormError(props: { error: string | null }) {
  return (
    <div role="alert" class={styles.alert}>
      <Show when={props.error}>
        {(error) => <p class={[styles.message, styles.err]}>{error()}</p>}
      </Show>
    </div>
  );
}

export function Submit(props: { busy: boolean; children: JSX.Element }) {
  return (
    <Button type="submit" variant="primary" class={styles.submit} aria-disabled={aria(props.busy)}>
      {props.children}
    </Button>
  );
}

/** Someone backed out, such as by closing a dialog. Not an error worth showing. */
export class Dismissed extends Error {
  constructor() {
    super("dismissed");
    this.name = "Dismissed";
  }
}

/**
 * Runs one request at a time for a form: a second submit while the first is in flight does
 * nothing, and a failure becomes the form's error message.
 */
export function useAction<A extends unknown[]>(run: (...args: A) => Promise<void>) {
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  // A signal read right after its write still shows the old value, so a plain flag guards.
  let running = false;
  const start = async (...args: A) => {
    if (running) {
      return;
    }
    running = true;
    setBusy(true);
    setError(null);
    try {
      await run(...args);
    } catch (failure) {
      setError(failure instanceof Dismissed ? null : errorMessage(failure));
    } finally {
      running = false;
      setBusy(false);
    }
  };
  return { busy, error, setError, start };
}

/** The named text fields of a submitted form. */
export function formValues(event: SubmitEvent): (name: string) => string {
  event.preventDefault();
  const data = new FormData(event.currentTarget as HTMLFormElement);
  return (name) => {
    const value = data.get(name);
    return typeof value === "string" ? value : "";
  };
}
