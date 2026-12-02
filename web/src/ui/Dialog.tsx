import type { JSX } from "@solidjs/web";
import { createEffect, Show } from "solid-js";

import { focusables, trapTab, uniqueId } from "./focus";

import styles from "./Dialog.module.css";

export interface DialogProps {
  open: boolean;
  onClose: () => void;
  title: string;
  /** Keep the title for assistive technology only. */
  hideTitle?: boolean;
  variant?: "center" | "drawer" | "top";
  children: JSX.Element;
}

/**
 * A modal dialog on <dialog>.showModal(), which makes the rest of the page inert. Tab stays
 * inside, Escape and backdrop clicks close it, and focus goes back where it came from.
 */
export function Dialog(props: DialogProps) {
  const titleId = uniqueId("dialog-title");
  let dialog: HTMLDialogElement | undefined;

  createEffect(
    () => props.open,
    (open) => {
      if (!open || !dialog || dialog.open) {
        return;
      }
      const returnTo =
        document.activeElement instanceof HTMLElement ? document.activeElement : null;
      const element = dialog;
      element.showModal();
      const preferred = element.querySelector<HTMLElement>("[data-autofocus]");
      (preferred ?? focusables(element)[0])?.focus();
      return () => {
        if (element.open) {
          element.close();
        }
        if (returnTo?.isConnected) {
          returnTo.focus();
        }
      };
    },
  );

  return (
    <dialog
      ref={(element) => {
        dialog = element;
        element.addEventListener("cancel", (event) => {
          event.preventDefault();
          props.onClose();
        });
        element.addEventListener("close", () => {
          if (props.open) {
            props.onClose();
          }
        });
        element.addEventListener("keydown", (event) => trapTab(event, element));
        // A click on the dialog itself, not its body, landed on the backdrop.
        element.addEventListener("click", (event) => {
          if (event.target === element) {
            props.onClose();
          }
        });
      }}
      class={[styles.dialog, styles[props.variant ?? "center"]]}
      aria-labelledby={titleId}
    >
      <div class={styles.body}>
        <div class={[styles.header, props.hideTitle && "visually-hidden"]}>
          <h2 id={titleId} class={styles.title}>
            {props.title}
          </h2>
          <Show when={!props.hideTitle}>
            <button
              type="button"
              class={styles.close}
              aria-label="Close"
              onClick={() => props.onClose()}
            >
              ×
            </button>
          </Show>
        </div>
        {props.children}
      </div>
    </dialog>
  );
}
