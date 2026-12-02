import { lazy, Loading, Show } from "solid-js";

import type { Inventory } from "./api";

import styles from "./machines.module.css";

// The form brings the debugger's start code; a machine page that cannot debug skips it.
const RemoteStartForm = lazy(() => import("../debugger/RemoteStart"), {
  export: "RemoteStartForm",
});

const PTRACE: Record<string, string> = {
  capability: "the agent has CAP_SYS_PTRACE",
  same_user: "the agent may trace processes of its own user",
};

/** Whether this machine takes remote debug sessions, why not when it does not, and a start. */
export function RemoteDebug(props: {
  debug: Inventory["debug"];
  machine: number;
  hostname: string;
  org: number;
  running: boolean;
}) {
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
          <Show
            when={props.running}
            fallback={<p class={styles.muted}>The agent is not running, so it cannot attach.</p>}
          >
            <Loading>
              <RemoteStartForm
                machines={[{ id: props.machine, hostname: props.hostname, org_id: props.org }]}
              />
            </Loading>
          </Show>
        </Show>
      )}
    </Show>
  );
}
