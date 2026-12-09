import type { JSX } from "@solidjs/web";
import { Show } from "solid-js";

import styles from "./home.module.css";

/** A titled card on Home, with an optional link to everything it samples. */
export function Panel(props: {
  title: string;
  more?: { href: string; label: string };
  children: JSX.Element;
}) {
  return (
    <section class={styles.panel} aria-label={props.title}>
      <div class={styles.panelHead}>
        <h2 class={styles.heading}>{props.title}</h2>
        <Show when={props.more}>
          {(more) => (
            <a class={styles.more} href={more().href}>
              {more().label}
            </a>
          )}
        </Show>
      </div>
      {props.children}
    </section>
  );
}

/** What a panel says when it has nothing yet, and where to go to change that. */
export function Empty(props: { children: JSX.Element; action?: { href: string; label: string } }) {
  return (
    <div class={styles.empty}>
      <p class={styles.meta}>{props.children}</p>
      <Show when={props.action}>
        {(action) => (
          <a class={styles.action} href={action().href}>
            {action().label}
          </a>
        )}
      </Show>
    </div>
  );
}
