import { createMemo } from "solid-js";

import { FlameGraph } from "../../charts/flame/FlameGraph";
import { createLoad } from "../async";
import { EMPTY_TREE, formatWeight, toFlame } from "../model";
import type { Session } from "../session";
import { Answered, loadTree } from "./common";

const EMPTY = toFlame(EMPTY_TREE, "");

/** The flamegraph of the shown capture; with a base, colored by each frame's change. */
export function FlamePane(props: { session: Session }) {
  const session = props.session;
  const state = createLoad(
    () => session.params(),
    (params) => loadTree(session, params),
  );
  const flame = createMemo(() => {
    const now = state();
    const tree = now.kind === "ready" ? now.value : now.last;
    return tree ? toFlame(tree, session.shown().capture.name) : null;
  });
  const label = () => {
    const { capture, base } = session.shown();
    return base
      ? `Flamegraph of ${capture.name} against ${base.name}`
      : `Flamegraph of ${capture.name}`;
  };

  return (
    <Answered state={state()} label="the flamegraph">
      {() => (
        <FlameGraph
          data={flame() ?? EMPTY}
          label={label()}
          focus={session.query().fg || null}
          onFocus={(path) => session.set({ fg: path ?? "" })}
          query={session.query().q}
          onQuery={(q) => session.set({ q }, { replace: true })}
          formatValue={(v) => formatWeight(v, session.shown().capture.summary.unit)}
        />
      )}
    </Answered>
  );
}
