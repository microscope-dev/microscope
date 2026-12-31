import type { JSX } from "@solidjs/web";
import { For } from "solid-js";

import { aria, uniqueId } from "./focus";

import styles from "./Tabs.module.css";

export interface Tab {
  id: string;
  label: string;
  disabled?: boolean | undefined;
}

export interface TabsProps {
  label: string;
  tabs: readonly Tab[];
  selected: string;
  onSelect: (id: string) => void;
  /** Take the height of the parent, and scroll the panel. */
  fill?: boolean;
  /** Renders the selected tab's panel. */
  children: JSX.Element;
}

/** Tabs with roving focus: arrows, Home, and End move between enabled tabs and select them. */
export function Tabs(props: TabsProps) {
  const id = uniqueId("tabs");
  let list: HTMLDivElement | undefined;

  const move = (event: KeyboardEvent) => {
    const enabled = props.tabs.filter((tab) => !tab.disabled);
    if (enabled.length === 0) return;
    const at = enabled.findIndex((tab) => tab.id === props.selected);
    const count = enabled.length;
    let next: number;
    switch (event.key) {
      case "ArrowRight":
        next = (at + 1) % count;
        break;
      case "ArrowLeft":
        next = (at - 1 + count) % count;
        break;
      case "Home":
        next = 0;
        break;
      case "End":
        next = count - 1;
        break;
      default:
        return;
    }
    event.preventDefault();
    const tab = enabled[next];
    if (tab) {
      props.onSelect(tab.id);
      list?.querySelector<HTMLElement>(`#${id}-tab-${CSS.escape(tab.id)}`)?.focus();
    }
  };

  return (
    <div class={[styles.tabs, props.fill && styles.fill]}>
      <div
        ref={(element) => {
          list = element;
        }}
        role="tablist"
        tabindex="-1"
        aria-label={props.label}
        class={styles.list}
        onKeyDown={move}
      >
        <For each={props.tabs} keyed={(tab) => tab.id}>
          {(tab) => (
            <button
              type="button"
              role="tab"
              id={`${id}-tab-${tab().id}`}
              aria-selected={aria(tab().id === props.selected)}
              aria-controls={`${id}-panel`}
              tabindex={tab().id === props.selected ? 0 : -1}
              disabled={tab().disabled}
              class={styles.tab}
              onClick={() => props.onSelect(tab().id)}
            >
              {tab().label}
            </button>
          )}
        </For>
      </div>
      <div
        role="tabpanel"
        id={`${id}-panel`}
        aria-labelledby={`${id}-tab-${props.selected}`}
        tabindex="0"
        class={styles.panel}
      >
        {props.children}
      </div>
    </div>
  );
}
