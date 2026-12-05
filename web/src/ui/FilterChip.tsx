import { Show } from "solid-js";

import { aria } from "./focus";

import styles from "./FilterChip.module.css";

export interface FilterChipProps {
  name: string;
  value: string;
  /** Hide the `name=` prefix visually when a surrounding group label already names the facet. */
  hideName?: boolean;
  /** Turns the chip into a toggle, with aria-pressed showing whether it applies. */
  active?: boolean;
  onToggle?: () => void;
  onRemove?: () => void;
}

/** One filter, such as env=prod, that can be switched on and off or removed. */
export function FilterChip(props: FilterChipProps) {
  return (
    <span class={[styles.chip, props.active === false && styles.off]}>
      <button
        type="button"
        class={styles.main}
        aria-label={`Filter ${props.name}=${props.value}`}
        aria-pressed={props.onToggle ? aria(props.active !== false) : undefined}
        onClick={() => props.onToggle?.()}
      >
        <Show when={!props.hideName}>
          <span class={styles.name}>{props.name}</span>
          <span class={styles.eq}>=</span>
        </Show>
        <span class={styles.value}>{props.value}</span>
      </button>
      <Show when={props.onRemove}>
        {(remove) => (
          <button
            type="button"
            class={styles.remove}
            aria-label={`Remove filter ${props.name}=${props.value}`}
            onClick={() => remove()()}
          >
            ×
          </button>
        )}
      </Show>
    </span>
  );
}
