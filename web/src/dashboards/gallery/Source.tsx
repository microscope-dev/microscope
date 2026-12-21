import { StreamLanguage } from "@codemirror/language";
import { javascript } from "@codemirror/legacy-modes/mode/javascript";
import { classHighlighter, highlightTree } from "@lezer/highlight";
import type { JSX } from "@solidjs/web";

import styles from "./gallery.module.css";

export function Source(props: { source: string }) {
  const text = props.source;
  const parts: JSX.Element[] = [];
  let offset = 0;
  highlightTree(
    StreamLanguage.define(javascript).parser.parse(text),
    classHighlighter,
    (from, to, classes) => {
      parts.push(text.slice(offset, from), <span class={classes}>{text.slice(from, to)}</span>);
      offset = to;
    },
  );
  return (
    <pre class={styles.code}>
      {parts}
      {text.slice(offset)}
    </pre>
  );
}
