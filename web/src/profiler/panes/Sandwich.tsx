import type { JSX } from "@solidjs/web";
import { createMemo, onCleanup } from "solid-js";

import { Visualization } from "../../dashboards/Visualization";
import { Sandbox } from "../../visualize/sandbox";
import type { Loaded } from "../async";
import { type CallTree, callTreeToResult } from "../model";
import { Answered } from "./common";

import styles from "../profiler.module.css";

/** A function's callers and callees as two flamegraphs, under a header of actions. */
export function SandwichView(props: {
  name: string;
  callers: Loaded<CallTree>;
  callees: Loaded<CallTree>;
  unit: string;
  /** The actions, as buttons. */
  children: JSX.Element;
}) {
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());

  const callerTree = createMemo(() =>
    props.callers.kind === "ready" ? callTreeToResult(props.callers.value, props.unit) : null,
  );
  const calleeTree = createMemo(() =>
    props.callees.kind === "ready" ? callTreeToResult(props.callees.value, props.unit) : null,
  );
  const callerMark = () =>
    props.callers.kind === "ready" && props.callers.value.baseWeight !== null
      ? "differential"
      : "flame";
  const calleeMark = () =>
    props.callees.kind === "ready" && props.callees.value.baseWeight !== null
      ? "differential"
      : "flame";

  return (
    <section class={styles.sandwich} aria-label={`Callers and callees of ${props.name}`}>
      <header class={styles.sandwichHead}>
        <h2 class={styles.sandwichTitle}>{props.name}</h2>
        <div class={styles.actions}>{props.children}</div>
      </header>
      <div class={styles.sandwichFlames}>
        <div class={styles.sandwichPart}>
          <h3 class={styles.partTitle}>Callers</h3>
          <Answered state={props.callers} label="the callers">
            {() => (
              <Visualization
                sandbox={sandbox}
                data={
                  callerTree() ?? { kind: "tree", frames: [], unit: props.unit, truncated: false }
                }
                view={callerMark()}
                viewportHeight={240}
                select={() => {}}
              />
            )}
          </Answered>
        </div>
        <div class={styles.sandwichPart}>
          <h3 class={styles.partTitle}>Callees</h3>
          <Answered state={props.callees} label="the callees">
            {() => (
              <Visualization
                sandbox={sandbox}
                data={
                  calleeTree() ?? { kind: "tree", frames: [], unit: props.unit, truncated: false }
                }
                view={calleeMark()}
                viewportHeight={240}
                select={() => {}}
              />
            )}
          </Answered>
        </div>
      </div>
    </section>
  );
}
