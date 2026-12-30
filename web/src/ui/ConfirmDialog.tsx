import type { JSX } from "@solidjs/web";
import { createEffect, createSignal, Show } from "solid-js";

import { Field, FormError } from "../auth/forms";
import { Button } from "./Button";
import { Dialog } from "./Dialog";
import { aria } from "./focus";

import styles from "./Dialog.module.css";

export interface ConfirmDialogProps {
  open: boolean;
  onClose: () => void;
  title: string;
  confirmLabel: string;
  cancelLabel?: string;
  variant?: "danger" | "primary";
  busy?: boolean;
  error?: string | null;
  onConfirm: () => void;
  focusCancel?: boolean;
  cancelFirst?: boolean;
  bodyClass?: string | undefined;
  actionsClass?: string | undefined;
  children?: JSX.Element;
}

/** Modal confirmation dialog with shared error display, busy gating, and action row. */
export function ConfirmDialog(props: ConfirmDialogProps) {
  const cancel = () => (
    <Button onClick={() => props.onClose()} data-autofocus={props.focusCancel ? "" : undefined}>
      {props.cancelLabel ?? "Cancel"}
    </Button>
  );
  const confirm = () => (
    <Button
      variant={props.variant ?? "danger"}
      aria-disabled={aria(Boolean(props.busy))}
      onClick={() => {
        if (!props.busy) props.onConfirm();
      }}
    >
      {props.confirmLabel}
    </Button>
  );
  const content = () => (
    <>
      {props.children}
      <FormError error={props.error ?? null} />
      <div class={props.actionsClass ?? styles.actions}>
        <Show
          when={props.cancelFirst}
          fallback={
            <>
              {confirm()}
              {cancel()}
            </>
          }
        >
          {cancel()}
          {confirm()}
        </Show>
      </div>
    </>
  );
  return (
    <Dialog open={props.open} onClose={props.onClose} title={props.title}>
      <Show when={props.bodyClass} fallback={content()}>
        {(cls) => <div class={cls()}>{content()}</div>}
      </Show>
    </Dialog>
  );
}

export interface TypedConfirmDialogProps {
  open: boolean;
  onClose: () => void;
  title: string;
  expected: string;
  confirmLabel: string;
  cancelLabel?: string;
  busy?: boolean;
  error?: string | null;
  onConfirm: () => void;
  formClass?: string | undefined;
  actionsClass?: string | undefined;
  children?: JSX.Element;
}

/** Destructive confirmation dialog requiring the user to type `expected` verbatim. */
export function TypedConfirmDialog(props: TypedConfirmDialogProps) {
  const [typed, setTyped] = createSignal("");
  createEffect(
    () => props.open,
    (open) => {
      if (open) setTyped("");
    },
  );
  const matches = () => typed().trim() === props.expected;
  return (
    <Dialog open={props.open} onClose={props.onClose} title={props.title}>
      <form
        class={props.formClass}
        onSubmit={(event) => {
          event.preventDefault();
          if (matches() && !props.busy) props.onConfirm();
        }}
      >
        {props.children}
        <Field
          label={`Type ${props.expected} to confirm`}
          name="confirm"
          value={typed()}
          onInput={setTyped}
          autofocus
        />
        <FormError error={props.error ?? null} />
        <div class={props.actionsClass ?? styles.actions}>
          <Button type="submit" variant="danger" disabled={Boolean(props.busy) || !matches()}>
            {props.confirmLabel}
          </Button>
          <Button onClick={() => props.onClose()}>{props.cancelLabel ?? "Cancel"}</Button>
        </div>
      </form>
    </Dialog>
  );
}
