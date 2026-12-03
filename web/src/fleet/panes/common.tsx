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

/** A pane body that waits for its first answer and says when the window is empty. */
export function Streamed<T>(props: {
  ws: Workspace;
  value: T | null;
  has: (value: T) => boolean;
  children: (value: () => T) => JSX.Element;
}) {
  return (
    <div class={styles.pane}>
      <Show when={props.value} fallback={<p class={styles.note}>Waiting for the fleet…</p>}>
        {(value) => (
          <Show when={props.has(value())} fallback={<EmptyWindow ws={props.ws} />}>
            {props.children(value)}
          </Show>
        )}
      </Show>
    </div>
  );
}
