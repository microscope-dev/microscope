import type { JSX } from "@solidjs/web";
import { Show } from "solid-js";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/States";
import type { Decoded, Filter } from "../../url";
import type { Live } from "../live";
import type { FleetDimensions } from "../model";
import { SCOPE, type Scope } from "../scope";
import { describeScope } from "../ScopeBar";
import type { VIEW } from "../view";

import styles from "../fleet.module.css";

export type View = Decoded<typeof VIEW>;

/** What every fleet pane reads and changes. */
export interface Workspace {
  live: Live;
  scope: () => Scope;
  setScope: (next: Partial<Scope>) => void;
  view: () => View;
  setView: (next: Partial<View>, options?: { replace?: boolean }) => void;
  dimensions: () => FleetDimensions | null;
  /** Shows the flamegraph tab zoomed to a frame and searching for a function. */
  showFlame: (path: string, query: string) => void;
}

/** Adds a dimension filter, or takes it away when it is already there. */
export function toggleFilter(ws: Workspace, key: string, value: string) {
  const list = ws.scope().filter;
  const has = (each: Filter) => each.key === key && each.value === value;
  ws.setScope({
    filter: list.some((each) => has(each))
      ? list.filter((each) => !has(each))
      : [...list, { key, value }],
  });
}

/** Says plainly that the window holds nothing, and offers the ways out. */
function EmptyWindow(props: { ws: Workspace }) {
  const scope = () => props.ws.scope();
  const sliced = () => scope().filter.length > 0 || scope().fn !== "";
  const widened = () => !SCOPE.range.equal(scope().range, SCOPE.range.fallback);
  return (
    <div class={styles.empty} data-empty-window>
      <EmptyState title="No samples in this window">
        <p>Nothing was recorded in {describeScope(scope())}.</p>
        <div class={styles.actions}>
          <Show when={widened()}>
            <Button onClick={() => props.ws.setScope({ range: SCOPE.range.fallback })}>
              Show the last hour
            </Button>
          </Show>
          <Show when={sliced()}>
            <Button onClick={() => props.ws.setScope({ filter: [], fn: "" })}>Clear filters</Button>
          </Show>
        </div>
      </EmptyState>
    </div>
  );
}

/** Why services stopped the stream for good, in a sentence. */
export function stoppedWhy(status: number): string {
  switch (status) {
    case 0: {
      return "The page stopped talking to services. Reload it to try again.";
    }
    case 401: {
      return "Sign in again to see the fleet.";
    }
    case 403: {
      return "You cannot see this fleet. Ask an owner of the organization for access.";
    }
    case 404: {
      return "There is no such fleet, or you are not in its organization.";
    }
    default: {
      return "Services would not stream this scope.";
    }
  }
}

/**
 * A pane body that waits for its first answer and says when the window is empty, or why no
 * answer will come.
 */
export function Streamed<T>(props: {
  ws: Workspace;
  value: T | null;
  has: (value: T) => boolean;
  /** Why services could not answer this pane, which replaces the wait or a stale answer. */
  failed: string | null;
  children: (value: () => T) => JSX.Element;
}) {
  const stopped = () => {
    const state = props.ws.live.state();
    return state.kind === "closed" ? state : null;
  };
  return (
    <div class={styles.pane}>
      <Show
        when={props.failed === null}
        fallback={
          <EmptyState title="Services could not answer this pane">
            <p>{props.failed}</p>
          </EmptyState>
        }
      >
        <Show
          when={props.value}
          fallback={
            <Show when={stopped()} fallback={<p class={styles.note}>Waiting for the fleet…</p>}>
              {(state) => (
                <EmptyState title="Not streaming">
                  <p>{stoppedWhy(state().status)}</p>
                </EmptyState>
              )}
            </Show>
          }
        >
          {(value) => (
            <Show when={props.has(value())} fallback={<EmptyWindow ws={props.ws} />}>
              {props.children(value)}
            </Show>
          )}
        </Show>
      </Show>
    </div>
  );
}
