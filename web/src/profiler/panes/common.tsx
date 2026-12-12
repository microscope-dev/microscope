import type { JSX } from "@solidjs/web";
import { Show } from "solid-js";

import { ErrorState, LoadingState } from "../../ui/States";
import { type Loaded, shown } from "../async";
import { type CallTree, decodeTree, type TreeAnswer } from "../model";
import type { Session } from "../session";

import styles from "../profiler.module.css";

/** Asks the shown capture for its call tree under the session's filters, plus `extra`. */
export async function loadTree(
  session: Session,
  params: Record<string, unknown>,
): Promise<CallTree> {
  const answer = await session.captureFor(params).source.query<TreeAnswer>("profileTree", params);
  return decodeTree(answer.value, answer.binary);
}

/**
 * A pane body that shows the last answer while the next loads, a spinner before the first,
 * and the error in place of the data when a query fails.
 */
export function Answered<T>(props: {
  state: Loaded<T>;
  label: string;
  /** Gets the answer as an accessor, so a newer answer updates the pane in place. */
  children: (value: () => T) => JSX.Element;
}) {
  const value = () => shown(props.state);
  return (
    <div class={styles.body} aria-busy={props.state.kind === "loading" ? "true" : "false"}>
      <Show when={props.state.kind === "error" ? props.state : null}>
        {(failed) => <ErrorState title={`Could not load ${props.label}`} error={failed().error} />}
      </Show>
      <Show when={props.state.kind !== "error"}>
        <Show when={value()} fallback={<LoadingState label={`Loading ${props.label}…`} />}>
          {(ready) => props.children(ready)}
        </Show>
      </Show>
    </div>
  );
}
