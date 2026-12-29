import { createEffect, createMemo, createSignal, For, onSettled, Show, untrack } from "solid-js";

import { isRecord } from "../../api";
import { Button } from "../../ui/Button";
import type { DebugSession, Frame, LineBreakpoint, Source as SourceRef } from "../session";
import type { Mark, SourceEditor } from "../source/codemirror";
import { labelSources } from "../sources";

import styles from "../panes.module.css";

/** The file and line a page shows, kept in the URL so a link opens the same place. */
export interface Focus {
  src: string;
  line: number;
}

/** Reads a file through the local server; the error says why it cannot be shown. */
export async function fetchSource(path: string, signal?: AbortSignal): Promise<string> {
  // The server reads every path from the root, so a relative one needs its slash too.
  const url = `/api/source${path.startsWith("/") ? "" : "/"}${path
    .split("/")
    .map((part) => encodeURIComponent(part))
    .join("/")}`;
  const response = await fetch(url, { credentials: "same-origin", ...(signal ? { signal } : {}) });
  const text = await response.text();
  if (!response.ok) {
    throw new Error(text || `${path} could not be read (${response.status})`);
  }
  return text;
}

const IDENTIFIER = /[A-Za-z_][A-Za-z0-9_]*/gu;
const MOST_HINT = 80;

/**
 * `name = value` hints for the lines leading up to the stopped line, for the locals each line
 * mentions. Only the stopped frame's own lines get them, since only there are the values current.
 */
export function inlineValues(
  lines: readonly string[],
  pc: number,
  locals: ReadonlyMap<string, string>,
  startLine: number | null = null,
  reach = 15,
): Map<number, string> {
  const floor = startLine !== null && startLine > 0 && startLine <= pc ? startLine : 1;
  const hints = new Map<number, string>();
  for (let line = Math.max(floor, pc - reach); line <= Math.min(pc, lines.length); line += 1) {
    const seen = new Set<string>();
    const parts: string[] = [];
    for (const [name] of (lines[line - 1] ?? "").matchAll(IDENTIFIER)) {
      const value = locals.get(name);
      if (value !== undefined && !seen.has(name)) {
        seen.add(name);
        parts.push(`${name} = ${value}`);
      }
    }
    if (parts.length > 0) {
      const text = parts.join(", ");
      hints.set(line, text.length > MOST_HINT ? `${text.slice(0, MOST_HINT - 1)}…` : text);
    }
  }
  return hints;
}

function markOf(each: LineBreakpoint): Mark {
  if (!each.enabled) {
    return "off";
  }
  if (!each.verified) {
    return "pending";
  }
  return each.condition || each.hitCondition ? "conditional" : "bound";
}

/** The locals of a frame, read for the inline hints. */
interface Locals {
  of: Frame;
  values: ReadonlyMap<string, string>;
  startLine: number | null;
}

const sameFunction = (a: Frame, b: Frame) => a.name === b.name && a.source?.path === b.source?.path;

const fileName = (path: string) => path.split("/").at(-1) ?? path;

export function SourcePane(props: {
  session: DebugSession;
  focus: () => Focus;
  setFocus: (focus: Focus) => void;
}) {
  const s = props.session;
  const [editor, setEditor] = createSignal<SourceEditor | null>(null);
  const [text, setText] = createSignal<{ path: string; text: string } | null>(null);
  const [failure, setFailure] = createSignal("");
  const [locals, setLocals] = createSignal<Locals | null>(null);
  const [showRuntime, setShowRuntime] = createSignal(false);
  let host: HTMLDivElement | undefined;
  // The line a click or the keyboard put the cursor on; the view is already there.
  let picked: Focus | null = null;

  const known = s.loadedSources;
  const programSources = createMemo(() => known().filter((each) => !each.deemphasized));
  const runtimeCount = createMemo(() => known().length - programSources().length);
  const visibleSources = createMemo(() => {
    const all = known();
    const program = programSources();
    const shown = showRuntime() || program.length === 0 ? all : program;
    return labelSources(shown, program);
  });

  const framePath = () => s.shownFrame()?.source?.path ?? "";
  const path = () => props.focus().src || framePath();
  const source = (): SourceRef => {
    const now = path();
    return known().find((each) => each.path === now) ?? { path: now, name: fileName(now) };
  };

  onSettled(() => {
    let editorNow: SourceEditor | null = null;
    let gone = false;
    const load = async () => {
      const { createSourceEditor } = await import("../source/codemirror");
      if (gone || !host) {
        return;
      }
      editorNow = createSourceEditor(host, {
        label: "Source",
        onToggle: (line) => {
          const current = path();
          if (!s.canControl() || current === "") {
            return;
          }
          const hasWebLine = (s.lines().get(current) ?? []).some((each) => each.line === line);
          if (!hasWebLine) {
            const consoleBp = s
              .consoleBreakpoints()
              .find((each) => each.source?.path === current && each.line === line);
            if (consoleBp) {
              s.removeConsoleBreakpoint(consoleBp.id);
              return;
            }
          }
          s.toggleLine(source(), line);
        },
        onCursor: (line) => {
          picked = { src: path(), line };
          props.setFocus(picked);
        },
      });
      setEditor(editorNow);
    };
    load().catch((error: unknown) => setFailure(`The editor failed to load: ${String(error)}`));
    return () => {
      gone = true;
      editorNow?.destroy();
    };
  });

  // The files the program was built from, for setting breakpoints before it stops anywhere.
  createEffect(
    () => [s.status(), s.epoch()] as const,
    ([status]) => {
      if (status === "idle") {
        return;
      }
      s.refreshLoadedSources().catch(() => {});
    },
  );

  createEffect(path, (now) => {
    if (now === "") {
      setText(null);
      setFailure("");
      return;
    }
    if (untrack(text)?.path === now) {
      return;
    }
    const abort = new AbortController();
    setFailure("");
    const load = async () => {
      try {
        setText({ path: now, text: await fetchSource(now, abort.signal) });
      } catch (error) {
        if (!abort.signal.aborted) {
          setText(null);
          setFailure(error instanceof Error ? error.message : String(error));
        }
      }
    };
    load().catch(() => {});
    return () => abort.abort();
  });

  // Locals of the selected frame, for the inline hints. The last ones stay until these arrive.
  createEffect(
    () => [s.frame(), s.held(), s.epoch()] as const,
    ([frame, held]) => {
      if (!frame) {
        if (!held) {
          setLocals(null);
        }
        return;
      }
      const load = async () => {
        const reply = await s.request("scopes", { frameId: frame.id });
        const scopes =
          isRecord(reply.body) && Array.isArray(reply.body.scopes) ? reply.body.scopes : [];
        const localScopes = scopes.filter(
          (scope): scope is Record<string, unknown> =>
            isRecord(scope) &&
            scope.expensive !== true &&
            typeof scope.variablesReference === "number" &&
            scope.variablesReference > 0,
        );
        if (localScopes.length === 0) {
          setLocals(null);
          return;
        }
        const scopeLine = localScopes.find(
          (scope) => typeof scope.line === "number" && scope.line > 0,
        )?.line;
        const replies = await Promise.all(
          localScopes.map((scope) =>
            s.request("variables", { variablesReference: scope.variablesReference }),
          ),
        );
        const found = new Map<string, string>();
        for (const vars of replies) {
          const list =
            isRecord(vars.body) && Array.isArray(vars.body.variables) ? vars.body.variables : [];
          for (const each of list) {
            if (
              isRecord(each) &&
              typeof each.name === "string" &&
              typeof each.value === "string" &&
              !found.has(each.name)
            ) {
              found.set(each.name, each.value);
            }
          }
        }
        if (s.frame() === frame) {
          setLocals({
            of: frame,
            values: found,
            startLine: typeof scopeLine === "number" ? scopeLine : null,
          });
        }
      };
      // No hints is fine when locals cannot be read.
      load().catch(() => {
        if (s.frame() === frame) {
          setLocals(null);
        }
      });
    },
  );

  const marks = createMemo(() => {
    const found = new Map<number, Mark>();
    const current = path();
    for (const each of s.consoleBreakpoints()) {
      if (each.source?.path === current && each.line !== null) {
        found.set(each.line, each.verified ? "bound" : "pending");
      }
    }
    for (const each of s.lines().get(current) ?? []) {
      found.set(each.line, markOf(each));
    }
    return found;
  });

  const pc = () => (framePath() === path() ? (s.shownFrame()?.line ?? null) : null);

  /** The text of the file to show, or null while the editor still has the last file's. */
  const ready = () => {
    const loaded = text();
    return loaded?.path === path() ? loaded : null;
  };

  createEffect(
    () => [editor(), text()] as const,
    ([view, loaded]) => {
      if (view && loaded) {
        view.setText(loaded.text, loaded.path);
      }
    },
  );

  createEffect(
    () => {
      const loaded = ready();
      const stopped = pc();
      const frame = s.shownFrame();
      const read = locals();
      const focus = props.focus();
      const target =
        focus.src === path() && focus.line > 0 && focus.line !== stopped ? focus.line : null;
      const values =
        loaded && stopped !== null && frame && read && sameFunction(read.of, frame)
          ? inlineValues(loaded.text.split("\n"), stopped, read.values, read.startLine)
          : new Map<number, string>();
      return { view: editor(), loaded, state: { pc: stopped, target, marks: marks(), values } };
    },
    ({ view, loaded, state }) => {
      if (view && loaded) {
        view.setState(state);
      }
    },
  );

  // Bring the stopped line or a linked line into view when either changes, but not a line the
  // cursor moved to: the person is looking at it, and centering it would jump the view.
  createEffect(
    () => {
      const stopped = pc();
      const focus = stopped === null ? props.focus() : null;
      const own = focus !== null && focus.src === picked?.src && focus.line === picked.line;
      return [editor(), ready(), stopped ?? focus?.line ?? 0, own] as const;
    },
    ([view, loaded, line, own]) => {
      if (view && loaded && line > 0 && !own) {
        view.reveal(line);
      }
    },
  );

  return (
    <div class={styles.pane}>
      <div class={styles.toolbar}>
        <label class={[styles.grow, styles.subtle]}>
          <span class="visually-hidden">Source file</span>
          <select
            class={styles.input}
            value={path()}
            onChange={(event) => props.setFocus({ src: event.currentTarget.value, line: 0 })}
          >
            <Show when={path() === ""}>
              <option value="">Pick a source file</option>
            </Show>
            <Show
              when={path() !== "" && !visibleSources().some((each) => each.source.path === path())}
            >
              <option value={path()}>{fileName(path())}</option>
            </Show>
            <For each={visibleSources()}>
              {(each) => (
                <option
                  value={each.source.path}
                  title={each.source.path}
                  selected={each.source.path === path()}
                >
                  {each.label}
                </option>
              )}
            </For>
          </select>
        </label>
        <Show when={runtimeCount() > 0 && programSources().length > 0}>
          <label
            class={styles.subtle}
            title="Include runtime, standard library, and node_modules sources"
          >
            <input
              type="checkbox"
              checked={showRuntime()}
              onChange={(event) => setShowRuntime(event.currentTarget.checked)}
            />{" "}
            Runtime ({runtimeCount()})
          </label>
        </Show>
        <Show
          when={framePath() !== "" && props.focus().src !== "" && props.focus().src !== framePath()}
        >
          <Button variant="ghost" onClick={() => props.setFocus({ src: "", line: 0 })}>
            Back to the stopped line
          </Button>
        </Show>
      </div>
      <Show when={failure()}>
        <p class={[styles.empty, styles.error]} role="alert">
          {failure()}
        </p>
      </Show>
      <Show when={path() === "" && !failure()}>
        <p class={styles.empty}>
          {s.shownStatus() === "stopped"
            ? "This frame has no source. Try Disassembly."
            : "Pick a file to set breakpoints in."}
        </p>
      </Show>
      <div
        ref={(element) => {
          host = element;
        }}
        class={styles.scroll}
        hidden={path() === "" || failure() !== ""}
        data-source={text()?.path ?? ""}
      />
    </div>
  );
}
