import { Match, Show, Switch } from "solid-js";

import type { Connection } from "./connection";
import type { SessionStatus } from "./protocol";
import type { ConnectionState } from "./transport";

import styles from "./ConnectionBar.module.css";

const STATUS: Record<SessionStatus, string> = {
  idle: "No program loaded",
  loaded: "Program loaded, not started",
  running: "Running",
  stopped: "Stopped",
  ended: "Program ended",
};

type Of<K extends ConnectionState["kind"]> = Extract<ConnectionState, { kind: K }>;

const narrow =
  <K extends ConnectionState["kind"]>(kind: K, state: () => ConnectionState) =>
  (): Of<K> | false => {
    const now = state();
    return now.kind === kind && (now as Of<K>);
  };

/** One line under the top bar that says whether the session is reachable and who is here. */
export function ConnectionBar(props: { connection: Connection }) {
  const state = () => props.connection.state();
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
              <span>{STATUS[props.connection.status()]}</span>
              <span aria-hidden="true">·</span>
              <span>{pages() === 1 ? "Only you" : `${pages()} people watching`}</span>
              <Show when={open().hello.role === "view"}>
                <span class={styles.badge}>View only</span>
              </Show>
            </output>
          )}
        </Match>
        <Match when>
          <output class={styles.text}>Connecting to microscope…</output>
        </Match>
      </Switch>
    </div>
  );
}
