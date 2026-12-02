import type { JSX } from "@solidjs/web";
import { createSignal } from "solid-js";

import { aria, focusables, place, type Placement, uniqueId } from "./focus";

import styles from "./Popover.module.css";

export interface PopoverProps {
  /** Visible trigger content. */
  label: JSX.Element;
  ariaLabel?: string;
  /** Names the panel for assistive technology. */
  title: string;
  placement?: Placement;
  triggerClass?: string;
  children: JSX.Element;
}

/** A non-modal panel under a button. Outside clicks and Escape close it. */
export function Popover(props: PopoverProps) {
  const id = uniqueId("popover");
  const [open, setOpen] = createSignal(false);
  let trigger: HTMLButtonElement | undefined;

  const bindPanel = (panel: HTMLDivElement) => {
    panel.addEventListener("beforetoggle", (event) => {
      if ((event as ToggleEvent).newState === "open" && trigger) {
        place(panel, trigger, props.placement ?? "bottom-start");
      }
    });
    panel.addEventListener("toggle", (event) => {
      const opened = (event as ToggleEvent).newState === "open";
      setOpen(opened);
      if (opened) {
        (focusables(panel)[0] ?? panel).focus();
      }
    });
    panel.addEventListener("keydown", (event) => {
      if (event.key === "Escape") {
        event.preventDefault();
        panel.hidePopover();
        trigger?.focus();
      }
    });
  };

  return (
    <>
      <button
        ref={(element) => {
          trigger = element;
        }}
        type="button"
        class={[styles.trigger, props.triggerClass]}
        aria-expanded={aria(open())}
        aria-controls={id}
        aria-label={props.ariaLabel}
        popovertarget={id}
      >
        {props.label}
      </button>
      <div
        ref={bindPanel}
        id={id}
        popover="auto"
        role="dialog"
        aria-label={props.title}
        tabindex="-1"
        class={styles.panel}
      >
        {props.children}
      </div>
    </>
  );
}
