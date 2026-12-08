import { createMemo, Show } from "solid-js";

import { FlameGraph } from "../../charts/flame/FlameGraph";
import { type CallTree, formatWeight, toFlame } from "../../profiler/model";
import { functionColumns, functionRows } from "../../profiler/panes/FunctionsPane";
import { heaviestPath, SandwichView } from "../../profiler/panes/Sandwich";
import { CallTreeView, TreeDirection } from "../../profiler/panes/TreePane";
import { Table } from "../../table/Table";
import { Button } from "../../ui/Button";
import { toast } from "../../ui/Toast";
import type { FleetFlame } from "../model";
import { callersOf, calleesOf, functionsOf, invertTree } from "../tree";
import { Streamed, type Workspace } from "./common";

import shared from "../../profiler/profiler.module.css";

const ROOT = "all";

const has = (answer: FleetFlame) => answer.tree.count > 0;

/** The fleet's flamegraph; a comparison colors each frame by its change. */
export function FlamePane(props: { ws: Workspace }) {
  const ws = props.ws;
  return (
    <Streamed ws={ws} value={ws.live.flame()} has={has} failed={ws.live.failed("flame")}>
      {(answer) => {
        const data = createMemo(() => toFlame(answer().tree, ROOT));
        return (
          <FlameGraph
            data={data()}
            label="Fleet flamegraph"
            focus={ws.view().fg === "" ? null : ws.view().fg}
            onFocus={(path) => ws.setView({ fg: path ?? "" })}
            query={ws.view().q}
            onQuery={(q) => ws.setView({ q }, { replace: true })}
            formatValue={(v) => formatWeight(v, answer().unit)}
          />
        );
      }}
    </Streamed>
  );
}

/** A function's callers and callees, with the actions that act on it. */
function Sandwich(props: { ws: Workspace; tree: CallTree; name: string; unit: string }) {
  const ws = props.ws;
  const callers = createMemo(() => callersOf(props.tree, props.name));
  const callees = createMemo(() => calleesOf(props.tree, props.name));
  const filtered = () => ws.scope().fn === props.name;
  const show = () => {
    const path = heaviestPath(props.tree, ROOT, props.name);
    if (path === null) {
      toast({ message: `${props.name} is not in the flamegraph`, tone: "err" });
      return;
    }
    ws.showFlame(path, props.name);
  };
  return (
    <SandwichView
      name={props.name}
      callers={{ kind: "ready", value: callers() }}
      callees={{ kind: "ready", value: callees() }}
      unit={props.unit}
    >
      <Button onClick={() => ws.setScope({ fn: filtered() ? "" : props.name })}>
        {filtered() ? "Clear stack filter" : "Filter stacks"}
      </Button>
      <Button variant="primary" onClick={show}>
        Show in Flamegraph
      </Button>
      <Button variant="ghost" onClick={() => ws.setView({ fx: "" })}>
        Close
      </Button>
    </SandwichView>
  );
}

/** Top Functions; opening one shows its callers and callees below the table. */
export function FunctionsPane(props: { ws: Workspace }) {
  const ws = props.ws;
  return (
    <Streamed ws={ws} value={ws.live.flame()} has={has} failed={ws.live.failed("flame")}>
      {(answer) => {
        const functions = createMemo(() => functionsOf(answer().tree));
        return (
          <div class={shared.split}>
            <div class={shared.body}>
              <p class={shared.hint}>
                Double-click a function, or press Enter, for its callers and callees.
              </p>
              <Table
                label="Top functions"
                rows={functionRows(functions(), "")}
                columns={functionColumns(functions(), answer().unit)}
                exportName="functions"
                onActivate={(row) => ws.setView({ fx: row.name })}
              />
            </div>
            <Show when={ws.view().fx}>
              {(name) => (
                <Sandwich ws={ws} tree={answer().tree} name={name()} unit={answer().unit} />
              )}
            </Show>
          </div>
        );
      }}
    </Streamed>
  );
}

/** The call tree, top-down from the roots or bottom-up from where time was spent. */
export function TreePane(props: { ws: Workspace }) {
  const ws = props.ws;
  const bottomUp = () => ws.view().tree === "bottom";
  return (
    <div class={shared.split}>
      <div class={shared.toolbar}>
        <TreeDirection
          bottomUp={bottomUp()}
          onChange={(bottom) => ws.setView({ tree: bottom ? "bottom" : "top" })}
        />
      </div>
      <Streamed ws={ws} value={ws.live.flame()} has={has} failed={ws.live.failed("flame")}>
        {(answer) => {
          const tree = createMemo(() => (bottomUp() ? invertTree(answer().tree) : answer().tree));
          return <CallTreeView tree={tree()} unit={answer().unit} />;
        }}
      </Streamed>
    </div>
  );
}
