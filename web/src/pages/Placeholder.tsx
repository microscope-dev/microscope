import type { JSX } from "@solidjs/web";
import { Show } from "solid-js";

import styles from "./pages.module.css";

/** The App Page frame. Pages that later epics build show what they will hold until then. */
export function AppPage(props: { title: string; children?: JSX.Element }) {
  return (
    <div class={styles.page}>
      <h1 class={styles.title}>{props.title}</h1>
      {props.children}
    </div>
  );
}

export function Placeholder(props: { title: string; epic: number; children?: JSX.Element }) {
  return (
    <AppPage title={props.title}>
      <p class={styles.note}>This page arrives in epic {props.epic} of the web UI rebuild.</p>
      <Show when={props.children}>{props.children}</Show>
    </AppPage>
  );
}

export function NotFound() {
  return (
    <AppPage title="Page not found">
      <p class={styles.note}>
        Nothing lives at this address. <a href="/app">Go home</a>.
      </p>
    </AppPage>
  );
}
