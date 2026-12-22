import { For, Show } from "solid-js";

import { aria } from "../../ui/focus";
import { failed } from "./filter";
import type { Log } from "./model";
import { since } from "./ruler";

import styles from "./trace.module.css";

function Severity(props: { log: Log }) {
  return (
    <span
      class={
        failed(props.log) ? styles.bad : props.log.severity === "warn" ? styles.warn : styles.muted
      }
    >
      {props.log.severity.toUpperCase()}
    </span>
  );
}

/** Every log of the trace. Choosing one selects the span that wrote it. */
export function LogList(props: {
  logs: readonly Log[];
  selected: (log: Log) => boolean;
  select: (log: Log) => void;
  color: (service: string) => string;
}) {
  return (
    <section class={styles.logs} aria-label="Logs">
      <For each={props.logs} fallback={<div class={styles.none}>No matching logs</div>}>
        {(log) => (
          <button
            type="button"
            class={styles.log}
            disabled={!log.span}
            aria-pressed={aria(props.selected(log))}
            onClick={() => props.select(log)}
          >
            <span class={styles.muted}>{since(log.at)}</span>
            <Severity log={log} />
            <span class={styles.source}>
              <i class={styles.square} style={{ background: props.color(log.service) }} />
              <span class={styles.cut}>{log.service}</span>
            </span>
            <span>{log.body}</span>
          </button>
        )}
      </For>
    </section>
  );
}

/** The logs of one span, with everything they carry. */
export function SpanLogs(props: { logs: readonly Log[] }) {
  return (
    <For each={props.logs} fallback={<div class={styles.none}>No logs</div>}>
      {(log) => (
        <div class={styles.log}>
          <span class={styles.muted}>{since(log.at)}</span>
          <Severity log={log} />
          <span>
            {log.body}
            <Show when={Object.keys(log.attrs).length > 0}>
              <For each={Object.entries(log.attrs)}>
                {([key, value]) => (
                  <span class={styles.extra}>
                    <span class={styles.muted}>{key}</span> {value}
                  </span>
                )}
              </For>
            </Show>
          </span>
        </div>
      )}
    </For>
  );
}
