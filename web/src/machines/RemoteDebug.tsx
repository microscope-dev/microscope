import { Show } from "solid-js";

import type { Inventory } from "./api";

import styles from "./machines.module.css";

const PTRACE: Record<string, string> = {
  capability: "the agent has CAP_SYS_PTRACE",
  same_user: "the agent may trace processes of its own user",
};

/** Whether this machine takes remote debug sessions, and why not when it does not. */
export function RemoteDebug(props: { debug: Inventory["debug"]; machine: number }) {
  return (
    <Show
      when={props.debug}
      fallback={<p class={styles.muted}>This agent is too old to report remote debugging.</p>}
    >
      {(debug) => (
        <Show
          when={debug().ready}
          fallback={
            <p class={styles.muted} data-testid="debug-readiness">
              Off. {debug().reason ?? "This machine has not opted in."}
            </p>
          }
        >
          <p data-testid="debug-readiness">
            Ready: {PTRACE[debug().ptrace ?? ""] ?? "the agent may attach a debugger"}.
          </p>
        </Show>
      )}
    </Show>
  );
}
