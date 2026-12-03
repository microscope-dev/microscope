import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";

import { FleetClient } from "./client";
import type { FleetBreakdown, FleetByMachine, FleetFlame } from "./model";
import type { StreamState } from "./stream";

export interface Live {
  client: FleetClient;
  state: () => StreamState;
  flame: () => FleetFlame | null;
  byMachine: () => FleetByMachine | null;
  breakdown: () => FleetBreakdown | null;
}

/**
 * Follows the live stream for a scope. A new scope starts a new stream and clears the old
 * answers, so a pane never shows one scope's data under another's bar. A new breakdown
 * dimension restarts the stream too, but only the breakdown's answer is stale then. A pinned
 * session's id lets services read the blocks it holds past retention.
 */
export function createLive(
  scope: () => Record<string, unknown>,
  breakdown: () => string,
  sessionId: number | null = null,
): Live {
  const client = new FleetClient();
  onCleanup(() => client.terminate());
  const [state, setState] = createSignal<StreamState>({ kind: "connecting" });
  const [flame, setFlame] = createSignal<FleetFlame | null>(null);
  const [byMachine, setByMachine] = createSignal<FleetByMachine | null>(null);
  const [split, setSplit] = createSignal<FleetBreakdown | null>(null);
  const scopeText = createMemo(() => JSON.stringify(scope()));
  const body = createMemo(() =>
    JSON.stringify({
      scope: JSON.parse(scopeText()) as unknown,
      ...(sessionId === null ? {} : { session_id: sessionId }),
      panes: [
        { kind: "flame", id: "flame" },
        { kind: "by_machine", id: "machines" },
        { kind: "breakdown", id: "breakdown", dimension: breakdown() },
      ],
    }),
  );

  let lastScope = "";
  createEffect(
    () => [body(), scopeText()] as const,
    ([raw, now]) => {
      if (now !== lastScope) {
        lastScope = now;
        setFlame(null);
        setByMachine(null);
      }
      setSplit(null);
      return client.stream(JSON.parse(raw), (message) => {
        if (message.type === "state") {
          setState(message.state);
        } else if (message.type === "pane" && message.kind === "flame") {
          setFlame(message.value);
        } else if (message.type === "pane" && message.kind === "by_machine") {
          setByMachine(message.value);
        } else if (message.type === "pane" && message.kind === "breakdown") {
          setSplit(message.value);
        }
      });
    },
  );
  return { client, state, flame, byMachine, breakdown: split };
}
