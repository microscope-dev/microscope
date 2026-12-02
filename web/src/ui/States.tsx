import type { JSX } from "@solidjs/web";
import { Show } from "solid-js";

import { Button } from "./Button";

import styles from "./States.module.css";

export function EmptyState(props: { title: string; children?: JSX.Element }) {
  return (
    <div class={styles.state}>
      <p class={styles.title}>{props.title}</p>
      <Show when={props.children}>
        <div class={styles.detail}>{props.children}</div>
      </Show>
    </div>
  );
}

export function LoadingState(props: { label: string }) {
  return (
    <output class={styles.state} aria-busy="true">
      <span class={styles.spinner} aria-hidden="true" />
      <span class={styles.detail}>{props.label}</span>
    </output>
  );
}

export function ErrorState(props: { title: string; error: unknown; onRetry?: () => void }) {
  const detail = () => (props.error instanceof Error ? props.error.message : String(props.error));
  return (
    <div class={[styles.state, styles.error]} role="alert">
      <p class={styles.title}>{props.title}</p>
      <p class={styles.detail}>{detail()}</p>
      <Show when={props.onRetry}>
        {(retry) => <Button onClick={() => retry()()}>Try again</Button>}
      </Show>
    </div>
  );
}
