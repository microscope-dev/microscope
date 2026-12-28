import { useNavigate } from "@solidjs/router";
import { onSettled } from "solid-js";

import { Page } from "../ui/PageFrame";

import styles from "../ui/page.module.css";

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
