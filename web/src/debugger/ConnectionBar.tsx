import { Match, Show, Switch } from "solid-js";

import type { Connection } from "./connection";
import type { SessionStatus } from "./protocol";
import type { ConnectionState } from "./transport";

import styles from "./ConnectionBar.module.css";

const STATUS: Record<SessionStatus, { label: string; short?: string }> = {
  idle: { label: "No program loaded", short: "Idle" },
  loaded: { label: "Program loaded, not started", short: "Ready" },
  running: { label: "Running" },
  stopped: { label: "Stopped" },
  ended: { label: "Program ended", short: "Ended" },
};

type Of<K extends ConnectionState["kind"]> = Extract<ConnectionState, { kind: K }>;

const narrow =
  <K extends ConnectionState["kind"]>(kind: K, state: () => ConnectionState) =>
  (): Of<K> | false => {
    const now = state();
    return now.kind === kind && (now as Of<K>);
  };

/** One line that says whether the session is reachable and who is here. */
export function ConnectionBar(props: { connection: Connection; status?: SessionStatus }) {
  const state = () => props.connection.state();
  const status = () => props.status ?? props.connection.status();
  const pages = () => props.connection.presence()?.pages.length ?? 1;

  return (
    <div class={styles.bar} data-state={state().kind}>
      <Switch>
        <Match when={narrow("reconnecting", state)()}>
          {(lost) => (
            <output class={styles.text}>
              Connection lost. Reconnecting (try {lost().attempt})…
            </output>
          )}
        </Match>
        <Match when={narrow("closed", state)()}>
          {(closed) => (
            <p class={styles.text} role="alert">
              {closed().reason}
            </p>
          )}
        </Match>
        <Match when={narrow("open", state)()}>
          {(open) => (
            <output class={styles.text}>
              <span class={styles.status} data-status={status()} title={STATUS[status()].label}>
                <span>{STATUS[status()].label}</span>
                <Show when={STATUS[status()].short}>
                  {(short) => <span class={styles.short}>{short()}</span>}
                </Show>
              </span>
              <span class={pages() === 1 ? styles.solo : undefined}>
                {pages() === 1 ? "Only you" : `${pages()} people watching`}
              </span>
              <Show when={open().hello.role === "view"}>
                <span class={styles.badge}>View only</span>
              </Show>
            </output>
          )}
        </Match>
        <Match when>
          <output class={styles.text}>Connecting to Microscope…</output>
        </Match>
      </Switch>
    </div>
  );
}
