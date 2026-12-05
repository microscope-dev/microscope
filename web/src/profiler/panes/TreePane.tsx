import { createMemo, createSignal, For, Show } from "solid-js";

import { aria } from "../../ui/focus";
import { createLoad } from "../async";
import {
  type CallTree,
  formatChange,
  formatWeight,
  percent,
  shareChange,
  subtreeEnds,
} from "../model";
import type { Session } from "../session";
import { Answered, loadTree } from "./common";

import styles from "../profiler.module.css";

/** The most rows the tree shows at once; deeper expansion past this is cut with a note. */
const MOST_ROWS = 2_000;

function moduleBase(module?: string | null): string {
  if (!module) {
    return "";
  }
  const slash = module.lastIndexOf("/");
  return slash >= 0 ? module.slice(slash + 1) : module;
}

/** The rows on screen: each node whose ancestors are all expanded, in preorder. */
export function visibleRows(tree: CallTree, open: ReadonlySet<string>, ends: Uint32Array) {
  // Each row carries its tree, so a row never reads the answer outside tracking.
  const rows: { node: number; path: string; tree: CallTree }[] = [];
  const paths: string[] = [];
  let node = 0;
  while (node < tree.count && rows.length < MOST_ROWS) {
    const depth = tree.depth[node] ?? 0;
    paths.length = depth;
    const key = tree.keys[tree.key[node] ?? 0];
    const name = key?.name ?? "";
    const mod = moduleBase(key?.module);
    const segment = mod ? `${name}\0${mod}` : name;
    const path = [...paths, segment].join(";");
    rows.push({ node, path, tree });
    paths.push(segment);
    // Skip a closed node's subtree; children start right after an open one.
    node = open.has(path) ? node + 1 : (ends[node] ?? tree.count);
  }
  return rows;
}

/** The two ways to read a call tree. */
export function TreeDirection(props: { bottomUp: boolean; onChange: (bottomUp: boolean) => void }) {
  return (
    <fieldset class={styles.segmented}>
      <legend class="visually-hidden">Direction</legend>
      <label>
        <input
          type="radio"
          name="tree-direction"
          checked={!props.bottomUp}
          onChange={() => props.onChange(false)}
        />
        Top-down
      </label>
      <label>
        <input
          type="radio"
          name="tree-direction"
          checked={props.bottomUp}
          onChange={() => props.onChange(true)}
        />
        Bottom-up
      </label>
    </fieldset>
  );
}

/**
 * An expandable call tree. Expanded rows are kept by path, so a new answer for the same view
 * keeps them open. A comparison adds each row's change in share.
 */
export function CallTreeView(props: { tree: CallTree; unit: string }) {
  const [open, setOpen] = createSignal<ReadonlySet<string>>(new Set());
  const toggle = (path: string) =>
    setOpen((now) => {
      const next = new Set(now);
      if (!next.delete(path)) {
        next.add(path);
      }
      return next;
    });
  const ends = createMemo(() => subtreeEnds(props.tree.depth));
  const rows = createMemo(() => visibleRows(props.tree, open(), ends()));
  return (
    <div role="tree" aria-label="Call tree" class={styles.tree}>
      <For each={rows()} keyed={(row) => row.path}>
        {(row) => {
          const leaf = () => (ends()[row().node] ?? 0) === row().node + 1;
          const expanded = () => open().has(row().path);
          const key = () => row().tree.keys[row().tree.key[row().node] ?? 0];
          const mod = () => {
            const name = key()?.name ?? "";
            return name.startsWith("[") ? "" : moduleBase(key()?.module);
          };
          const base = () => row().tree.baseTotal;
          return (
            <div
              role="treeitem"
              tabindex="0"
              aria-level={(row().tree.depth[row().node] ?? 0) + 1}
              aria-expanded={leaf() ? undefined : aria(expanded())}
              class={styles.treeRow}
              style={{
                "padding-left": `calc(var(--space-2) + ${row().tree.depth[row().node] ?? 0} * 1.2em)`,
              }}
              onClick={() => !leaf() && toggle(row().path)}
              onKeyDown={(event) => {
                if ((event.key === "Enter" || event.key === " ") && !leaf()) {
                  event.preventDefault();
                  toggle(row().path);
                } else if (event.key === "ArrowRight" && !leaf() && !expanded()) {
                  toggle(row().path);
                } else if (event.key === "ArrowLeft" && expanded()) {
                  toggle(row().path);
                }
              }}
            >
              <span class={styles.twisty} aria-hidden="true">
                {leaf() ? "" : expanded() ? "▾" : "▸"}
              </span>
              <span class={styles.treeName}>
                {key()?.name ?? ""}
                <Show when={mod()}>{(m) => <span class={styles.treeMod}>{m()}</span>}</Show>
              </span>
              <span class={styles.treeNum}>
                {formatWeight(row().tree.total[row().node] ?? 0, props.unit)}
              </span>
              <span class={styles.treeNum}>
                {percent(row().tree.total[row().node] ?? 0, row().tree.weight)}
              </span>
              <Show when={base()}>
                {(baseTotal) => (
                  <span class={styles.treeNum}>
                    {formatChange(
                      shareChange(
                        row().tree.total[row().node] ?? 0,
                        row().tree.weight,
                        baseTotal()[row().node] ?? 0,
                        row().tree.baseWeight ?? 0,
                      ),
                    )}
                  </span>
                )}
              </Show>
            </div>
          );
        }}
      </For>
    </div>
  );
}

/** The call tree, top-down from main or bottom-up from where time was spent. */
export function TreePane(props: { session: Session }) {
  const session = props.session;
  const bottomUp = () => session.query().tree === "bottom";
  const state = createLoad(
    () => ({ ...session.params(), invert: bottomUp() }),
    (params) => loadTree(session, params),
  );
  const unit = () => session.shown().capture.summary.unit;

  return (
    <div class={styles.split}>
      <div class={styles.toolbar}>
        <TreeDirection
          bottomUp={bottomUp()}
          onChange={(bottom) => session.set({ tree: bottom ? "bottom" : "top" })}
        />
      </div>
      <Answered state={state()} label="the call tree">
        {(answer) => <CallTreeView tree={answer()} unit={unit()} />}
      </Answered>
    </div>
  );
}
