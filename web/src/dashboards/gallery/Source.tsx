import styles from "./gallery.module.css";

export function Source(props: { source: string }) {
  return <pre class={styles.code}>{props.source}</pre>;
}
