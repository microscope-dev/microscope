import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";

import { FleetClient } from "./client";
import type { FleetBreakdown, FleetByMachine, FleetFlame } from "./model";
import type { Scope } from "./scope";
import type { StreamKind, StreamState } from "./stream";

export interface Live {
  client: FleetClient;
  state: () => StreamState;
  flame: () => FleetFlame | null;
  byMachine: () => FleetByMachine | null;
  /** When services answered byMachine, in epoch nanoseconds; a relative window ends here. */
  byMachineAtNs: () => number | null;
  breakdown: () => FleetBreakdown | null;
  /** Why services could not answer a pane of this kind, until it next answers. */
  failed: (kind: StreamKind) => string | null;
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
  const [byMachineAtNs, setByMachineAtNs] = createSignal<number | null>(null);
  const [split, setSplit] = createSignal<FleetBreakdown | null>(null);
  const [failures, setFailures] = createSignal<Partial<Record<StreamKind, string>>>({});
  const settle = (kind: StreamKind, message: string | undefined) =>
    setFailures((now) => ({ ...now, [kind]: message }));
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
        setByMachineAtNs(null);
        setFailures({});
      }
      setSplit(null);
      settle("breakdown", undefined);
      return client.stream(JSON.parse(raw), (message) => {
        if (message.type === "pane") {
          settle(message.kind, undefined);
        }
        if (message.type === "state") {
          setState(message.state);
        } else if (message.type === "pane_error") {
          settle(message.kind, message.message);
        } else if (message.type === "pane" && message.kind === "flame") {
          setFlame(message.value);
        } else if (message.type === "pane" && message.kind === "by_machine") {
          setByMachine(message.value);
          setByMachineAtNs(message.serverTimeNs);
        } else if (message.type === "pane" && message.kind === "breakdown") {
          setSplit(message.value);
        }
      });
    },
  );
  return {
    client,
    state,
    flame,
    byMachine,
    byMachineAtNs,
    breakdown: split,
    failed: (kind) => failures()[kind] ?? null,
  };
}

type Moving = Pick<Scope, "range" | "refresh">;

/** Whether the workspace follows new data: only a relative window that refreshes does. */
export const following = (state: StreamState, scope: Moving) =>
  state.kind === "live" && scope.range.kind === "relative" && scope.refresh !== "off";

/** What the stream is doing, in a few words. */
export function describeState(state: StreamState, scope: Moving): string {
  switch (state.kind) {
    case "connecting": {
      return "Connecting…";
    }
    case "live": {
      if (scope.range.kind === "absolute") {
        return "Fixed window";
      }
      if (scope.refresh === "off") {
        return "Not refreshing";
      }
      const machines = state.watchedMachines;
      return machines > 0 ? `Live · ${machines} machine${machines === 1 ? "" : "s"}` : "Live";
    }
    case "reconnecting": {
      return `Reconnecting in ${Math.ceil(state.delayMs / 1000)}s`;
    }
    case "closed": {
      return state.status === 401
        ? "Sign in to see the fleet"
        : state.status === 403
          ? "You cannot see this fleet"
          : "Stopped";
    }
  }
}
