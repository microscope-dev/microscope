import type { JSX } from "@solidjs/web";
import {
  createContext,
  createEffect,
  createMemo,
  createSignal,
  For,
  Show,
  untrack,
  useContext,
} from "solid-js";

import type { DebugSession } from "../session";
import { parseValues, type Recall, type Value } from "../values";

import styles from "../panes.module.css";
import own from "./ValueTree.module.css";

/** Children load this many at a time; arrays of a million elements page in on request. */
export const PAGE = 100;
/** The debugger answers at most 1024 children per ask (MAX_CHILDREN in src/dap/inspect.rs). */
const MOST_PER_ASK = 1000;

export interface TreeHost {
  session: DebugSession;
  recall: Recall;
  /** Assigns a value; rejects with the debugger's reason. */
  set?: ((row: Value, parentRef: number, text: string) => Promise<unknown>) | undefined;
  showMemory?: ((address: string) => void) | undefined;
  /** Show the Plot & actions column (defaults to true). */
  plot?: boolean | undefined;
}

/** Values and the stop they were read at. */
export interface ReadRows {
  stop: number;
  list: Value[];
}

/**
 * The stop a read starts at. If the read fails once the program has `left` that stop, the failure
 * says nothing: the next stop reads again.
 */
export function readingAt(session: DebugSession): { stop: number; left: () => boolean } {
  const at = untrack(session.atStop);
  return {
    stop: at ?? untrack(session.stops)[0]?.seq ?? 0,
    left: () => at !== null && session.atStop() !== at,
  };
}

interface Tree extends TreeHost {
  readonly showPlot: boolean;
  isOpen(key: string): boolean;
  toggle(key: string): void;
}

const TreeContext = createContext<Tree | null>(null);

function useTree(): Tree {
  const tree = useContext(TreeContext);
  if (!tree) {
    throw new Error("value rows need a tree");
  }
  return tree;
}

/** Name | Type | Value | Plot. Open rows stay open across stops, so a deep value is followed. */
export function ValueTree(props: TreeHost & { label: string; children: JSX.Element }) {
  const [open, setOpen] = createSignal<ReadonlySet<string>>(new Set());
  const tree: Tree = {
    get session() {
      return props.session;
    },
    get recall() {
      return props.recall;
    },
    get set() {
      return props.set;
    },
    get showMemory() {
      return props.showMemory;
    },
    get showPlot() {
      return props.plot !== false;
    },
    isOpen: (key) => open().has(key),
    toggle: (key) =>
      setOpen((now) => {
        const next = new Set(now);
        if (!next.delete(key)) {
          next.add(key);
        }
        return next;
      }),
  };
  return (
    <TreeContext value={tree}>
      <div
        class={[own.tree, { [own.noPlot ?? ""]: !tree.showPlot }]}
        role="group"
        aria-label={props.label}
      >
        <div class={[own.row, own.head]} aria-hidden="true">
          <span>Name</span>
          <span>Type</span>
          <span>Value</span>
          <Show when={tree.showPlot}>
            <span>Plot</span>
          </Show>
        </div>
        {props.children}
      </div>
    </TreeContext>
  );
}

/** Rows that share a parent; names repeat for shadowed locals, so each gets its occurrence. */
export function Rows(props: {
  rows: readonly Value[];
  stop: number;
  parent: string;
  parentRef: number;
  depth: number;
}) {
  const items = createMemo(() => {
    const seen = new Map<string, number>();
    return props.rows.map((row) => {
      const occurrence = (seen.get(row.name) ?? 0) + 1;
      seen.set(row.name, occurrence);
      return { key: `${props.parent}/${row.name}~${occurrence}`, row };
    });
  });
  return (
    <ul class={own.list}>
      <For each={items()} keyed={(item) => item.key}>
        {(item) => (
          <ValueRow
            row={item().row}
            stop={props.stop}
            id={item().key}
            parentRef={props.parentRef}
            depth={props.depth}
          />
        )}
      </For>
    </ul>
  );
}

export function ValueRow(props: {
  row: Value;
  /** The stop the value was read at, which is not the latest one until it is read again. */
  stop: number;
  id: string;
  parentRef: number;
  depth: number;
  /** Shown in place of the value, such as why a watch expression failed. */
  error?: string | undefined;
  /** A placeholder while the value is read; it is not a value to remember. */
  pending?: boolean | undefined;
  actions?: JSX.Element;
}) {
  const tree = useTree();
  const open = () => props.row.ref > 0 && tree.isOpen(props.id);
  const was = createMemo(() =>
    props.error || props.pending
      ? undefined
      : tree.recall.note(props.stop, props.id, props.row.value),
  );
  const changed = () => was() !== undefined && was() !== props.row.value;
  // The history grows when the row is noted, so it is read after `was`.
  const points = createMemo(() => {
    was();
    return tree.showPlot ? tree.recall.points(props.id) : [];
  });
  const indent = () => ({ "padding-left": `calc(${props.depth} * var(--space-3))` });
  const editable = () =>
    tree.set !== undefined &&
    !props.row.readOnly &&
    !props.error &&
    tree.session.canControl() &&
    !tree.session.core() &&
    tree.session.shownStatus() === "stopped";

  return (
    <li class={own.item}>
      <div class={own.row}>
        <span class={own.name} style={indent()}>
          <Show when={props.row.ref > 0} fallback={<span class={own.twist} />}>
            <button
              type="button"
              class={own.twist}
              aria-label={`${open() ? "Close" : "Open"} ${props.row.name}`}
              aria-expanded={open() ? "true" : "false"}
              onClick={() => tree.toggle(props.id)}
            >
              {open() ? "▾" : "▸"}
            </button>
          </Show>
          <span class={styles.grow} title={props.row.path ?? props.row.name}>
            {props.row.name}
          </span>
        </span>
        <span class={[own.type, styles.subtle]} title={props.row.type}>
          {props.row.type}
        </span>
        <Show
          when={!props.error}
          fallback={
            <span class={[own.value, styles.error]} title={props.error}>
              {props.error}
            </span>
          }
        >
          <ValueText
            row={props.row}
            parentRef={props.parentRef}
            editable={editable()}
            changed={changed()}
            was={was()}
          />
        </Show>
        <Show when={tree.showPlot}>
          <span class={own.plot}>
            <Sparkline points={points()} />
            <span class={own.actions}>
              <Show when={props.row.memory !== null && tree.showMemory}>
                <button
                  type="button"
                  class={own.action}
                  aria-label={`Memory of ${props.row.name}`}
                  title="Show in Memory"
                  onClick={() => tree.showMemory?.(props.row.memory ?? "")}
                >
                  Memory
                </button>
              </Show>
              {props.actions}
            </span>
          </span>
        </Show>
      </div>
      <Show when={open()}>
        <Children parent={props.row} id={props.id} depth={props.depth + 1} />
      </Show>
    </li>
  );
}

function ValueText(props: {
  row: Value;
  parentRef: number;
  editable: boolean;
  changed: boolean;
  was: string | undefined;
}) {
  const tree = useTree();
  const [editing, setEditing] = createSignal(false);
  const [error, setError] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  let shown: HTMLButtonElement | undefined;
  // Focus goes back to the value once the form closes, not to the page.
  let refocus = false;

  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    const input = new FormData(event.currentTarget as HTMLFormElement).get("value");
    if (typeof input !== "string" || input.trim() === "" || !tree.set) {
      return;
    }
    const set = tree.set;
    setBusy(true);
    setError("");
    const send = async () => {
      try {
        await set(props.row, props.parentRef, input.trim());
        refocus = true;
        setEditing(false);
      } catch (failure) {
        setError(failure instanceof Error ? failure.message : String(failure));
      } finally {
        setBusy(false);
      }
    };
    send().catch(() => {});
  };
  const cancel = (keepFocus: boolean) => {
    refocus = keepFocus;
    setEditing(false);
    setError("");
  };
  const title = () =>
    [props.changed ? `was ${props.was}` : "", props.editable ? "Double-click to change" : ""]
      .filter(Boolean)
      .join("\n") || props.row.value;

  return (
    <Show
      when={editing() && props.editable}
      fallback={
        <Show
          when={props.editable}
          fallback={
            <span class={[own.value, { [own.changed ?? ""]: props.changed }]} title={title()}>
              {props.row.value}
            </span>
          }
        >
          <button
            ref={(node) => {
              shown = node;
              if (refocus) {
                refocus = false;
                queueMicrotask(() => shown?.focus());
              }
            }}
            type="button"
            class={[own.value, own.editable, { [own.changed ?? ""]: props.changed }]}
            aria-label={`${props.row.name} = ${props.row.value}. Press Enter to change it`}
            title={title()}
            onDblClick={() => setEditing(true)}
            onKeyDown={(event) => {
              if (event.key === "Enter" || event.key === "F2") {
                event.preventDefault();
                setEditing(true);
              }
            }}
          >
            {props.row.value}
          </button>
        </Show>
      }
    >
      <form class={own.edit} onSubmit={submit}>
        <input
          class={styles.input}
          name="value"
          aria-label={`New value of ${props.row.name}`}
          aria-invalid={error() ? "true" : undefined}
          value={props.row.value}
          disabled={busy()}
          ref={(node) =>
            queueMicrotask(() => {
              node.focus();
              node.select();
            })
          }
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              event.stopPropagation();
              cancel(true);
            }
          }}
          onBlur={() => {
            // Closing by Escape or a commit removes the field, which can blur it too.
            if (!refocus && !error() && !busy()) {
              cancel(false);
            }
          }}
        />
        <Show when={error()}>
          <span class={styles.error} role="alert">
            {error()}
          </span>
        </Show>
      </form>
    </Show>
  );
}

function Sparkline(props: { points: readonly number[] }) {
  const path = createMemo(() => {
    const points = props.points;
    if (points.length < 2) {
      return "";
    }
    const low = Math.min(...points);
    const high = Math.max(...points);
    const span = high - low || 1;
    const step = 60 / (points.length - 1);
    return points
      .map(
        (each, at) => `${(at * step).toFixed(1)},${(14 - ((each - low) / span) * 12).toFixed(1)}`,
      )
      .join(" ");
  });
  return (
    <Show when={path() !== ""}>
      <svg
        class={own.spark}
        viewBox="0 0 60 16"
        aria-hidden="true"
        data-points={props.points.length}
      >
        <polyline points={path()} />
      </svg>
    </Show>
  );
}

/**
 * A value's children, a page at a time. They are read again when the parent is: a parent read
 * at a new stop, or after a change, brings a new reference. A console result is never read
 * again, so its children stay what they were when it was evaluated.
 */
function Children(props: { parent: Value; id: string; depth: number }) {
  const tree = useTree();
  const [rows, setRows] = createSignal<ReadRows | null>(null);
  const [failure, setFailure] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const total = () =>
    props.parent.indexed !== null || props.parent.named !== null
      ? (props.parent.indexed ?? 0) + (props.parent.named ?? 0)
      : null;
  // The reference the rows are for; an answer for an older one is dropped.
  let reading = 0;

  /** Reads `count` rows from `start`, in as many asks as the debugger's limit per ask needs. */
  const read = (ref: number, start: number, count: number) => {
    setBusy(true);
    const { stop, left } = readingAt(tree.session);
    const load = async () => {
      try {
        const offsets: number[] = [];
        for (let at = 0; at < count; at += MOST_PER_ASK) {
          offsets.push(at);
        }
        const replies = await Promise.all(
          offsets.map((at) =>
            tree.session.request("variables", {
              variablesReference: ref,
              start: start + at,
              count: Math.min(MOST_PER_ASK, count - at),
            }),
          ),
        );
        const got = replies.flatMap((reply) => parseValues(reply.body));
        if (ref === reading) {
          setRows((now) => ({ stop, list: start === 0 ? got : [...(now?.list ?? []), ...got] }));
          setFailure("");
        }
      } catch (error) {
        if (ref === reading && !left()) {
          setFailure(error instanceof Error ? error.message : String(error));
        }
      } finally {
        if (ref === reading) {
          setBusy(false);
        }
      }
    };
    load().catch(() => {});
  };

  // A new reference reads again as many rows as were shown, so an open list keeps its place.
  createEffect(
    () => props.parent.ref,
    (ref) => {
      reading = ref;
      read(ref, 0, Math.max(PAGE, untrack(rows)?.list.length ?? 0));
    },
  );

  const more = () => {
    const all = total();
    const have = rows()?.list.length ?? 0;
    return all !== null && have < all ? Math.min(PAGE, all - have) : 0;
  };
  const showMore = () => {
    if (!busy()) {
      read(reading, rows()?.list.length ?? 0, PAGE);
    }
  };

  return (
    <>
      <Show when={failure()}>
        <p
          class={[own.note, styles.error]}
          style={{ "padding-left": `calc(${props.depth} * var(--space-3))` }}
        >
          {failure()}
        </p>
      </Show>
      <Show when={rows()} fallback={<p class={[own.note, styles.subtle]}>Loading…</p>}>
        {(now) => (
          <Rows
            rows={now().list}
            stop={now().stop}
            parent={props.id}
            parentRef={props.parent.ref}
            depth={props.depth}
          />
        )}
      </Show>
      <Show when={more() > 0}>
        <button
          type="button"
          class={own.more}
          style={{ "margin-left": `calc(${props.depth} * var(--space-3) + var(--space-4))` }}
          disabled={busy()}
          onClick={showMore}
        >
          Show {more()} more of {total()?.toLocaleString()}
        </button>
      </Show>
    </>
  );
}
