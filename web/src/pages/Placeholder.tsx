import { useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { onSettled } from "solid-js";

import { Page } from "../ui/PageFrame";

import styles from "../ui/page.module.css";

/** A page that a later epic builds. */
export function Placeholder(props: { title: string; epic: number; children?: JSX.Element }) {
  return (
    <Page title={props.title}>
      <p class={styles.muted}>This page arrives in epic {props.epic} of the web UI rebuild.</p>
      {props.children}
    </Page>
  );
}

export function NotFound() {
  return (
    <Page title="Page not found">
      <p class={styles.muted}>
        Nothing lives at this address. <a href="/app">Go home</a>.
      </p>
    </Page>
  );
}

/** Replaces this address with another, such as /app/debug with its start page. */
export function Redirect(props: { to: string }) {
  const navigate = useNavigate();
  onSettled(() => navigate(props.to, { replace: true }));
  return null;
}
