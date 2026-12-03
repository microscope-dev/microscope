import { createSignal, For, Show } from "solid-js";

import { isRecord } from "../../api";
import type { DebugSession } from "../session";
import { createRecall, parseValue, type Value } from "../values";
import { ValueRow, ValueTree } from "./ValueTree";

import styles from "../panes.module.css";
import own from "./Console.module.css";

const ENTRIES = 200;
const HISTORY = 100;
const HISTORY_KEY = "microscope.debug.console";

interface Entry {
  id: number;
  line: string;
  /** A value with children opens in place; plain text, such as `bt`, shows as is. */
  value: Value | null;
  text: string;
  error: string;
  pending: boolean;
}

export interface Completion {
  label: string;
  /** 1-based column the completion replaces from, and how many characters it replaces. */
  start: number;
  length: number;
}

export function parseCompletions(body: unknown, column: number): Completion[] {
  const list = isRecord(body) && Array.isArray(body.targets) ? body.targets : [];
  return list
    .filter((each) => isRecord(each) && typeof each.label === "string")
    .map((each) => ({
      label: String(each.label),
      start: typeof each.start === "number" ? each.start : column,
      length: typeof each.length === "number" ? each.length : 0,
    }));
}

/** The line with a completion applied, and where the cursor goes after it. */
export function complete(line: string, pick: Completion): { line: string; cursor: number } {
  const from = Math.max(0, Math.min(line.length, pick.start - 1));
  const to = Math.min(line.length, from + pick.length);
  const next = line.slice(0, from) + pick.label + line.slice(to);
  return { line: next, cursor: from + pick.label.length };
}

function loadHistory(): string[] {
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(HISTORY_KEY) ?? "[]");
    return Array.isArray(saved) ? saved.filter((each) => typeof each === "string") : [];
  } catch {
    return [];
  }
}

/** Expressions and microscope commands (bt, info, set…) in the selected frame. */
export function ConsolePane(props: { session: DebugSession }) {
  const s = props.session;
  const recall = createRecall();
  const [entries, setEntries] = createSignal<Entry[]>([]);
  const [completions, setCompletions] = createSignal<Completion[]>([]);
  const [active, setActive] = createSignal(0);
  let history = loadHistory();
  let back = -1;
  let next = 1;
  let input: HTMLInputElement | undefined;
  let log: HTMLDivElement | undefined;

  const update = (id: number, change: Partial<Entry>) =>
    setEntries((now) => now.map((each) => (each.id === id ? { ...each, ...change } : each)));

  const remember = (line: string) => {
    history = [...history.filter((each) => each !== line), line].slice(-HISTORY);
    back = -1;
    try {
      localStorage.setItem(HISTORY_KEY, JSON.stringify(history));
    } catch {
      // History still lasts the page.
    }
  };

  const run = (line: string) => {
    const id = next++;
    remember(line);
    setEntries((now) =>
      [...now, { id, line, value: null, text: "", error: "", pending: true }].slice(-ENTRIES),
    );
    queueMicrotask(() => log?.scrollTo({ top: log.scrollHeight }));
    const frame = s.frame();
    const ask = async () => {
      try {
        const reply = await s.request("evaluate", {
          expression: line,
          context: "repl",
          ...(frame ? { frameId: frame.id } : {}),
        });
        const body = isRecord(reply.body) ? reply.body : {};
        const value = parseValue(body, line);
        update(id, { pending: false, value: value.ref > 0 ? value : null, text: value.value });
        queueMicrotask(() => log?.scrollTo({ top: log.scrollHeight }));
      } catch (error) {
        update(id, {
          pending: false,
          error: error instanceof Error ? error.message : String(error),
        });
      }
    };
    ask().catch(() => {});
  };

  const accept = (pick: Completion) => {
    if (!input) {
      return;
    }
    const done = complete(input.value, pick);
    input.value = done.line;
    input.setSelectionRange(done.cursor, done.cursor);
    setCompletions([]);
  };

  // The latest completions ask. Typing, sending the line, or leaving the field makes it stale.
  let asked = 0;
  const forget = () => {
    asked += 1;
    setCompletions([]);
  };

  const suggest = () => {
    if (!input) {
      return;
    }
    const field = input;
    const line = field.value;
    const column = (field.selectionStart ?? line.length) + 1;
    const frame = s.frame();
    asked += 1;
    const mine = asked;
    // Only an answer for the text and cursor still there may change them.
    const current = () =>
      mine === asked &&
      field.value === line &&
      (field.selectionStart ?? field.value.length) + 1 === column;
    const ask = async () => {
      try {
        const reply = await s.request("completions", {
          text: line,
          column,
          ...(frame ? { frameId: frame.id } : {}),
        });
        if (!current()) {
          return;
        }
        const found = parseCompletions(reply.body, column);
        const only = found[0];
        if (found.length === 1 && only) {
          accept(only);
        } else {
          setActive(0);
          setCompletions(found);
        }
      } catch {
        if (current()) {
          setCompletions([]);
        }
      }
    };
    ask().catch(() => {});
  };

  const onKey = (event: KeyboardEvent) => {
    const node = event.currentTarget as HTMLInputElement;
    const open = completions();
    if (open.length > 0) {
      if (event.key === "ArrowDown" || event.key === "ArrowUp") {
        event.preventDefault();
        const step = event.key === "ArrowDown" ? 1 : -1;
        setActive((now) => (now + step + open.length) % open.length);
        return;
      }
      if (event.key === "Enter" || event.key === "Tab") {
        event.preventDefault();
        const pick = open[active()];
        if (pick) {
          accept(pick);
        }
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setCompletions([]);
        return;
      }
    }
    if (event.key === "Tab" && !event.shiftKey && node.value.trim() !== "") {
      event.preventDefault();
      suggest();
    } else if (event.key === "ArrowUp" && history.length > 0) {
      event.preventDefault();
      back = back === -1 ? history.length - 1 : Math.max(0, back - 1);
      node.value = history[back] ?? "";
    } else if (event.key === "ArrowDown" && back !== -1) {
      event.preventDefault();
      back = back + 1 >= history.length ? -1 : back + 1;
      node.value = back === -1 ? "" : (history[back] ?? "");
    }
  };

  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    const line = input?.value.trim() ?? "";
    if (line !== "" && completions().length === 0) {
      forget();
      run(line);
      if (input) {
        input.value = "";
      }
    }
  };

  const listId = "console-completions";

  return (
    <div class={styles.pane}>
      <div
        ref={(node) => {
          log = node;
        }}
        class={[styles.scroll, own.log]}
        role="log"
        aria-label="Console output"
      >
        <Show
          when={entries().length > 0}
          fallback={
            <p class={styles.empty}>
              {/* A remote agent refuses commands, so its console offers expressions only. */}
              {s.connection.remote ? (
                "Type an expression. Tab completes."
              ) : (
                <>
                  Type an expression or a command such as <code>bt</code>. Tab completes.
                </>
              )}
            </p>
          }
        >
          <ValueTree label="Console results" session={s} recall={recall}>
            <For each={entries()} keyed={(each) => each.id}>
              {(entry) => (
                <div class={own.entry} data-entry={entry().id}>
                  <div class={own.line}>
                    <span aria-hidden="true">›</span> {entry().line}
                  </div>
                  <Show when={entry().pending}>
                    <div class={[own.result, styles.subtle]}>…</div>
                  </Show>
                  <Show when={entry().error}>
                    <div class={[own.result, styles.error]} role="alert">
                      {entry().error}
                    </div>
                  </Show>
                  <Show
                    when={entry().value}
                    fallback={
                      <Show when={!entry().pending && !entry().error}>
                        <pre class={own.result}>{entry().text}</pre>
                      </Show>
                    }
                  >
                    {(value) => (
                      <ul class={own.tree}>
                        <ValueRow
                          row={value()}
                          id={`console/${entry().id}`}
                          parentRef={0}
                          depth={0}
                        />
                      </ul>
                    )}
                  </Show>
                </div>
              )}
            </For>
          </ValueTree>
        </Show>
      </div>
      <form class={own.prompt} onSubmit={submit}>
        <span aria-hidden="true">›</span>
        <input
          ref={(node) => {
            input = node;
          }}
          class={[styles.input, styles.grow, styles.mono]}
          aria-label="Console input"
          role="combobox"
          aria-expanded={completions().length > 0 ? "true" : "false"}
          aria-controls={completions().length > 0 ? listId : undefined}
          aria-autocomplete="list"
          aria-activedescendant={completions().length > 0 ? `${listId}-${active()}` : undefined}
          autocomplete="off"
          spellcheck={false}
          disabled={!s.canControl()}
          placeholder={
            s.connection.remote && s.connection.state().kind === "closed"
              ? "The session has ended"
              : s.canControl()
                ? s.connection.remote
                  ? "Expression"
                  : "Expression or command"
                : "Only the person in control can type here"
          }
          onKeyDown={onKey}
          onInput={forget}
          onBlur={forget}
        />
        <Show when={completions().length > 0}>
          <div id={listId} class={own.completions} role="listbox" aria-label="Completions">
            <For each={completions()}>
              {(pick, at) => (
                // The input keeps focus and the keys, as a combobox expects.
                <div
                  id={`${listId}-${at()}`}
                  role="option"
                  tabindex="-1"
                  aria-selected={at() === active() ? "true" : "false"}
                  class={own.option}
                  onMouseDown={(event) => {
                    event.preventDefault();
                    accept(pick);
                  }}
                >
                  {pick.label}
                </div>
              )}
            </For>
          </div>
        </Show>
      </form>
    </div>
  );
}
