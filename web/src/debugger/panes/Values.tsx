import { createEffect, createMemo, createSignal, For, Show, untrack } from "solid-js";

import { isRecord } from "../../api";
import { Button } from "../../ui/Button";
import { toast } from "../../ui/Toast";
import { DebugIcon } from "../Icon";
import type { DebugSession } from "../session";
import {
  createRecall,
  parseScopes,
  parseValue,
  parseValues,
  type Scope,
  type Value,
} from "../values";
import { readingAt, type ReadRows, Rows, ValueRow, ValueTree } from "./ValueTree";

import styles from "../panes.module.css";
import own from "./ValueTree.module.css";

export interface ValuePaneProps {
  session: DebugSession;
  showMemory: (address: string) => void;
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error));

/** Assigns through the row's parent list, or by expression for a top-level watch. */
function assign(session: DebugSession, row: Value, parentRef: number, text: string) {
  const frame = session.frame();
  return parentRef > 0
    ? session.request("setVariable", { variablesReference: parentRef, name: row.name, value: text })
    : session.request("setExpression", {
        expression: row.path ?? row.name,
        value: text,
        ...(frame ? { frameId: frame.id } : {}),
      });
}

/**
 * Waits for a frame first seen at the latest stop so panes never query
 * a frame reference belonging to an earlier stop while stepping or awaiting the new stack.
 */
function useStopFrame(session: DebugSession) {
  const seenAt = new WeakMap<object, number>();
  return createMemo(() => {
    const frame = session.frame();
    const stop = session.stops()[0]?.seq ?? 0;
    if (frame && !seenAt.has(frame)) {
      seenAt.set(frame, stop);
    }
    return session.status() === "stopped" && frame && seenAt.get(frame) === stop ? frame : null;
  });
}

/** The selected frame's scopes, refetched at every stop and frame pick, and kept until then. */
function useScopes(session: DebugSession) {
  const [scopes, setScopes] = createSignal<Scope[] | null>(null);
  const [failure, setFailure] = createSignal("");
  const activeFrame = useStopFrame(session);
  createEffect(
    () => [activeFrame(), session.held(), session.epoch()] as const,
    ([frame, held]) => {
      if (!frame) {
        if (!held) {
          setScopes(null);
          setFailure("");
        }
        return;
      }
      let current = true;
      const asking = () => current && activeFrame() === frame;
      const load = async () => {
        try {
          const reply = await session.read("scopes", { frameId: frame.id });
          if (asking()) {
            setScopes(parseScopes(reply.body));
            setFailure("");
          }
        } catch (error) {
          if (asking()) {
            setScopes([]);
            setFailure(message(error));
          }
        }
      };
      load().catch(() => {});
      return () => {
        current = false;
      };
    },
  );
  return { scopes, failure };
}

/** A scope's values. Scopes are read again at every stop and change, each with a new reference. */
function ScopeRows(props: { session: DebugSession; scope: Scope }) {
  const [rows, setRows] = createSignal<ReadRows | null>(null);
  const [failure, setFailure] = createSignal("");
  createEffect(
    () => props.scope.ref,
    (ref) => {
      let current = true;
      const { stop, left } = readingAt(props.session);
      const load = async () => {
        try {
          const reply = await props.session.read("variables", { variablesReference: ref });
          if (current) {
            setRows({ stop, list: parseValues(reply.body) });
            setFailure("");
          }
        } catch (error) {
          if (current && !left()) {
            setFailure(message(error));
          }
        }
      };
      load().catch(() => {});
      return () => {
        current = false;
      };
    },
  );
  return (
    <>
      <Show when={failure()}>
        <p class={[own.note, styles.error]}>{failure()}</p>
      </Show>
      <Show when={rows()}>
        {(now) => (
          <Show
            when={now().list.length > 0}
            fallback={<p class={[own.note, styles.subtle]}>None here.</p>}
          >
            <Rows
              rows={now().list}
              stop={now().stop}
              parent={props.scope.name}
              parentRef={props.scope.ref}
              depth={0}
            />
          </Show>
        )}
      </Show>
    </>
  );
}

/** One scope under a heading. Costly scopes, such as statics, load only when opened. */
function ScopeSection(props: { session: DebugSession; scope: Scope }) {
  const [open, setOpen] = createSignal(untrack(() => !props.scope.expensive));
  return (
    <section aria-label={props.scope.name}>
      <h3 class={own.section}>
        <button
          type="button"
          class={own.scope}
          aria-expanded={open() ? "true" : "false"}
          onClick={() => setOpen((now) => !now)}
        >
          <DebugIcon name={open() ? "down" : "forward"} />
          {props.scope.name}
        </button>
      </h3>
      <Show when={open()}>
        <ScopeRows session={props.session} scope={props.scope} />
      </Show>
    </section>
  );
}

function notStopped(session: DebugSession) {
  return session.status() === "running"
    ? "The program is running. Pause it to read values."
    : "Values show when the program stops.";
}

export function VariablesPane(props: ValuePaneProps) {
  const s = props.session;
  const recall = createRecall();
  const { scopes, failure } = useScopes(s);
  return (
    <div class={styles.pane}>
      <div class={styles.scroll}>
        <Show when={scopes()} fallback={<p class={styles.empty}>{notStopped(s)}</p>}>
          {(list) => (
            <ValueTree
              label="Variables"
              session={s}
              recall={recall}
              set={(row, parentRef, text) => assign(s, row, parentRef, text)}
              showMemory={props.showMemory}
            >
              <Show when={failure()}>
                <p class={[styles.empty, styles.error]}>{failure()}</p>
              </Show>
              {/* Keyed by name, so an open scope, and a value being edited, last a new read. */}
              <For
                each={list().filter((each) => !each.registers && each.ref > 0)}
                keyed={(scope) => scope.name}
              >
                {(scope) => <ScopeSection session={s} scope={scope()} />}
              </For>
            </ValueTree>
          )}
        </Show>
      </div>
    </div>
  );
}

export function RegistersPane(props: ValuePaneProps) {
  const s = props.session;
  const recall = createRecall();
  const { scopes, failure } = useScopes(s);
  const registers = () => scopes()?.find((each) => each.registers) ?? null;
  return (
    <div class={styles.pane}>
      <div class={styles.scroll}>
        <Show when={scopes()} fallback={<p class={styles.empty}>{notStopped(s)}</p>}>
          <Show
            when={registers()}
            fallback={
              <p class={styles.empty}>{failure() || "This frame has no registers to show."}</p>
            }
          >
            {(scope) => (
              <ValueTree
                label="Registers"
                registers
                session={s}
                recall={recall}
                set={(row, parentRef, text) => assign(s, row, parentRef, text)}
              >
                <ScopeRows session={s} scope={scope()} />
              </ValueTree>
            )}
          </Show>
        </Show>
      </div>
    </div>
  );
}

interface Watched {
  expression: string;
  stop: number;
  value: Value | null;
  error: string;
}

export function WatchPane(props: ValuePaneProps) {
  const s = props.session;
  const recall = createRecall();
  const [results, setResults] = createSignal<ReadonlyMap<string, Watched>>(new Map());
  const activeFrame = useStopFrame(s);

  createEffect(
    () => [s.watches(), activeFrame(), s.held(), s.epoch()] as const,
    ([list, frame, held]) => {
      if (!frame) {
        if (!held) {
          setResults(new Map());
        }
        return;
      }
      let current = true;
      const { stop } = readingAt(s);
      const evaluate = async (expression: string): Promise<Watched> => {
        try {
          const reply = await s.request("evaluate", {
            expression,
            frameId: frame.id,
            context: "watch",
          });
          const body = isRecord(reply.body) ? reply.body : {};
          return { expression, stop, value: parseValue(body, expression), error: "" };
        } catch (error) {
          return { expression, stop, value: null, error: message(error) };
        }
      };
      const load = async () => {
        const all = await Promise.all(list.map((each) => evaluate(each)));
        if (current && activeFrame() === frame && s.status() === "stopped") {
          setResults(new Map(all.map((each) => [each.expression, each])));
        }
      };
      load().catch(() => {});
      return () => {
        current = false;
      };
    },
  );

  const add = (event: SubmitEvent) => {
    event.preventDefault();
    const form = event.currentTarget as HTMLFormElement;
    const text = new FormData(form).get("expression");
    if (typeof text === "string" && text.trim() !== "") {
      s.addWatch(text);
      form.reset();
    }
  };

  const blank = (expression: string): Value => ({
    name: expression,
    value: s.shownStatus() === "stopped" ? "…" : "",
    type: "",
    ref: 0,
    named: null,
    indexed: null,
    path: expression,
    memory: null,
    readOnly: true,
  });

  const stopOnChange = (expression: string) => {
    s.watch(expression).then(
      () => toast({ message: `Stopping when ${expression} changes`, tone: "ok" }),
      (error: unknown) => toast({ message: message(error), tone: "err" }),
    );
  };

  return (
    <div class={styles.pane}>
      <form class={styles.toolbar} onSubmit={add}>
        <input
          class={[styles.input, styles.grow]}
          name="expression"
          aria-label="Watch expression"
          placeholder="Expression, e.g. record->count"
          autocomplete="off"
        />
        <Button type="submit">
          <DebugIcon name="add" />
          Add
        </Button>
      </form>
      <div class={styles.scroll}>
        <Show
          when={s.watches().length > 0}
          fallback={<p class={styles.empty}>Watch expressions show here at every stop.</p>}
        >
          <ValueTree
            label="Watch"
            session={s}
            recall={recall}
            set={(row, parentRef, text) => assign(s, row, parentRef, text)}
            showMemory={props.showMemory}
          >
            <ul class={own.list}>
              <For each={s.watches()}>
                {(expression) => {
                  const result = () => results().get(expression);
                  return (
                    <ValueRow
                      row={result()?.value ?? blank(expression)}
                      stop={result()?.stop ?? 0}
                      id={`watch/${expression}`}
                      parentRef={0}
                      depth={0}
                      error={result()?.error || undefined}
                      pending={result() === undefined}
                      actions={
                        <>
                          <Show
                            when={
                              s.canControl() &&
                              !s.core() &&
                              result()?.value?.memory !== null &&
                              result()?.value !== undefined
                            }
                          >
                            <button
                              type="button"
                              class={own.action}
                              aria-label={`Stop when ${expression} changes`}
                              title="Stop when it changes"
                              onClick={() => stopOnChange(expression)}
                            >
                              <DebugIcon name="watchpoint" />
                            </button>
                          </Show>
                          <button
                            type="button"
                            class={own.action}
                            aria-label={`Remove ${expression}`}
                            title="Remove"
                            onClick={() => s.removeWatch(expression)}
                          >
                            <DebugIcon name="close" />
                          </button>
                        </>
                      }
                    />
                  );
                }}
              </For>
            </ul>
          </ValueTree>
        </Show>
      </div>
    </div>
  );
}
