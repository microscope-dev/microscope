import type { JSX } from "@solidjs/web";
import { createMemo } from "solid-js";

import { FlameGraph } from "../../charts/flame/FlameGraph";
import type { Loaded } from "../async";
import { type CallTree, EMPTY_TREE, formatWeight, toFlame } from "../model";
import { Answered } from "./common";

import styles from "../profiler.module.css";

const EMPTY = toFlame(EMPTY_TREE, "all");

/** A function's callers and callees as two flamegraphs, under a header of actions. */
export function SandwichView(props: {
  name: string;
  callers: Loaded<CallTree>;
  callees: Loaded<CallTree>;
  unit: string;
  /** The actions, as buttons. */
  children: JSX.Element;
}) {
  const callerFlame = createMemo(() =>
    props.callers.kind === "ready" ? toFlame(props.callers.value, "all") : null,
  );
  const calleeFlame = createMemo(() =>
    props.callees.kind === "ready" ? toFlame(props.callees.value, "all") : null,
  );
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
              <FlameGraph
                data={callerFlame() ?? EMPTY}
                label={`Callers of ${props.name}`}
                orientation="flame"
                formatValue={(v) => formatWeight(v, props.unit)}
              />
            )}
          </Answered>
        </div>
        <div class={styles.sandwichPart}>
          <h3 class={styles.partTitle}>Callees</h3>
          <Answered state={props.callees} label="the callees">
            {() => (
              <FlameGraph
                data={calleeFlame() ?? EMPTY}
                label={`Callees of ${props.name}`}
                formatValue={(v) => formatWeight(v, props.unit)}
              />
            )}
          </Answered>
        </div>
      </div>
    </section>
  );
}
