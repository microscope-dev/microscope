import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";

import { FleetClient } from "./client";
import type { FleetFlame, FleetOverTime } from "./model";
import type { StreamState } from "./stream";

/** The panes a workspace streams. By Machine and Breakdown join them in M9.3. */
const PANES = [
  { kind: "over_time", id: "over-time" },
  { kind: "flame", id: "flame" },
] as const;

export interface Live {
  client: FleetClient;
  state: () => StreamState;
  overTime: () => FleetOverTime | null;
  flame: () => FleetFlame | null;
}

/**
 * Follows the live stream for a scope. A new scope starts a new stream and clears the old
 * answers, so a pane never shows one scope's data under another's bar.
 */
export function createLive(scope: () => Record<string, unknown>): Live {
  const client = new FleetClient();
  onCleanup(() => client.terminate());
  const [state, setState] = createSignal<StreamState>({ kind: "connecting" });
  const [overTime, setOverTime] = createSignal<FleetOverTime | null>(null);
  const [flame, setFlame] = createSignal<FleetFlame | null>(null);
  const body = createMemo(() => JSON.stringify({ scope: scope(), panes: PANES }));

  createEffect(body, (raw) => {
    setOverTime(null);
    setFlame(null);
    return client.stream(JSON.parse(raw), (message) => {
      if (message.type === "state") {
        setState(message.state);
      } else if (message.type === "pane" && message.kind === "over_time") {
        setOverTime(message.value);
      } else if (message.type === "pane" && message.kind === "flame") {
        setFlame(message.value);
      }
    });
  });
  return { client, state, overTime, flame };
}
