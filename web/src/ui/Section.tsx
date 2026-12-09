import type { JSX } from "@solidjs/web";

import styles from "./page.module.css";

/** A titled block on a settings page. */
export function Section(props: { title: string; children: JSX.Element }) {
  return (
    <section class={styles.section} aria-label={props.title}>
      <h2 class={styles.heading}>{props.title}</h2>
      {props.children}
    </section>
  );
}
