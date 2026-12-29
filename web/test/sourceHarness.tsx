import { untrack } from "solid-js";

import { createLocals, type Focus, SourcePane } from "../src/debugger/panes/Source";
import type { DebugSession } from "../src/debugger/session";
import { createNavigation } from "../src/debugger/source/navigation";
import { createDock, definePanes, type Dock } from "../src/dock/Dock";
import { group } from "../src/dock/layout";

export function SourceHarness(props: {
  session: DebugSession;
  focus: () => Focus;
  setFocus: (next: Focus) => void;
}) {
  let dock: Dock;
  const s = props.session;
  const layout = group(["source"]);
  dock = createDock({
    panes: definePanes({ product: { id: "source-test" } }, [
      { id: "source", title: "Source", render: () => null },
    ]),
    context: () => null,
    presets: [],
    get documents() {
      return nav.documents;
    },
    store: { read: () => layout, write: () => {} },
  });
  const nav = createNavigation(
    s,
    s.connection,
    untrack(props.focus),
    props.setFocus,
    () => dock,
    () => null,
  );

  const locals = createLocals(s);
  return <SourcePane session={s} id="source" nav={nav} locals={locals} />;
}
