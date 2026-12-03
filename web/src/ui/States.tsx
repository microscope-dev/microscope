import type { JSX } from "@solidjs/web";
import { Show } from "solid-js";

import { ApiError, NO_ANSWER } from "../api";
import { errorMessage } from "../auth/errors";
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

/** Failures that may well pass on a second try: no answer, too many requests, or a server fault. */
const retryable = (error: unknown) =>
  error instanceof ApiError &&
  (error.status === NO_ANSWER || error.status === 429 || error.status >= 500);

/**
 * A failure in a sentence. A page that cannot retry on its own still offers a reload when the
 * failure may pass.
 */
export function ErrorState(props: { title: string; error: unknown; onRetry?: () => void }) {
  const retry = () =>
    props.onRetry ?? (retryable(props.error) ? () => window.location.reload() : undefined);
  return (
    <div class={[styles.state, styles.error]} role="alert">
      <p class={styles.title}>{props.title}</p>
      <p class={styles.detail}>{errorMessage(props.error)}</p>
      <Show when={retry()}>{(again) => <Button onClick={() => again()()}>Try again</Button>}</Show>
    </div>
  );
}
