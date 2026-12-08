import type { JSX } from "@solidjs/web";
import { createMemo } from "solid-js";

import { pathOf } from "../../charts/flame/data";
import { FlameGraph } from "../../charts/flame/FlameGraph";
import { Button } from "../../ui/Button";
import { toast } from "../../ui/Toast";
import { createLoad, type Loaded } from "../async";
import { type CallTree, EMPTY_TREE, formatWeight, toFlame } from "../model";
import type { Session } from "../session";
import type { TransformOp } from "../state";
import { Answered, loadTree } from "./common";

import styles from "../profiler.module.css";

const EMPTY = toFlame(EMPTY_TREE, "all");

/** Adds a stack filter on a function to what the panes already show. */
function narrowed(params: Record<string, unknown>, name: string, invert: boolean) {
  const transforms = Array.isArray(params.transforms) ? params.transforms : [];
  return { ...params, invert, transforms: [...transforms, { op: "focus", name }] };
}

/** The flamegraph path of the heaviest frame of a function, to zoom to it, or null. */
export function heaviestPath(tree: CallTree, rootName: string, name: string): string | null {
  const flame = toFlame(tree, rootName);
  let best = -1;
  for (let frame = 1; frame < flame.count; frame += 1) {
    if (
      // Frame i + 1 is tree node i; match the function, not a label that names its line.
      tree.keys[tree.key[frame - 1] ?? 0]?.name === name &&
      (best < 0 || (flame.total[frame] ?? 0) > (flame.total[best] ?? 0))
    ) {
      best = frame;
    }
  }
  return best < 0 ? null : pathOf(flame, best);
}

/**
 * A function's callers above it and callees below it: the stacks through it, inverted and not.
 * Its actions turn the function into a stack filter or find it in the main flamegraph.
 */
export function Sandwich(props: { session: Session; name: string }) {
  const session = props.session;
  const callers = createLoad(
    () => narrowed(session.params(), props.name, true),
    (params) => loadTree(session, params),
  );
  const callees = createLoad(
    () => narrowed(session.params(), props.name, false),
    (params) => loadTree(session, params),
  );
  const capture = () => session.shown().capture.name;

  const filter = (op: TransformOp) => {
    const tf = session.query().tf;
    if (!tf.some((each) => each.key === op && each.value === props.name)) {
      session.set({ tf: [...tf, { key: op, value: props.name }], fn: "", fg: "" });
    }
  };

  /** Zooms the main flamegraph to the heaviest stack through this function. */
  const showInFlamegraph = async () => {
    const tree = await loadTree(session, session.params());
    const path = heaviestPath(tree, capture(), props.name);
    if (path === null) {
      toast({ message: `${props.name} is not in the flamegraph`, tone: "err" });
      return;
    }
    session.set({ fg: path, q: props.name });
    session.reveal("flamegraph");
  };

  return (
    <SandwichView
      name={props.name}
      callers={callers()}
      callees={callees()}
      unit={session.shown().capture.summary.unit}
    >
      <Button onClick={() => void showInFlamegraph()}>Show in flamegraph</Button>
      <Button onClick={() => filter("focus")}>Focus on it</Button>
      <Button onClick={() => filter("drop")}>Hide stacks through it</Button>
      <Button onClick={() => filter("merge")}>Merge it away</Button>
      <Button variant="ghost" onClick={() => session.set({ fn: "" })}>
        Close
      </Button>
    </SandwichView>
  );
}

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
