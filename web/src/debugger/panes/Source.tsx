import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { isRecord } from "../../api";
import { Button } from "../../ui/Button";
import type { DebugSession, LineBreakpoint, Source as SourceRef } from "../session";
import type { Mark, SourceEditor } from "../source/codemirror";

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
  reach = 15,
): Map<number, string> {
  const hints = new Map<number, string>();
  for (let line = Math.max(1, pc - reach); line <= Math.min(pc, lines.length); line += 1) {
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
  const [locals, setLocals] = createSignal<ReadonlyMap<string, string>>(new Map());
  const [known, setKnown] = createSignal<readonly SourceRef[]>([]);
  let host: HTMLDivElement | undefined;
  // The line a click or the keyboard put the cursor on; the view is already there.
  let picked: Focus | null = null;

  const framePath = () => s.frame()?.source?.path ?? "";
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
          if (s.canControl() && path() !== "") {
            s.toggleLine(source(), line);
          }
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

  const loadSources = async () => {
    const reply = await s.request("loadedSources");
    const list =
      isRecord(reply.body) && Array.isArray(reply.body.sources) ? reply.body.sources : [];
    setKnown(
      list
        .filter(
          (each): each is Record<string, unknown> =>
            isRecord(each) && typeof each.path === "string",
        )
        .map((each) => ({
          path: String(each.path),
          name: String(each.name ?? fileName(String(each.path))),
        })),
    );
  };

  // The files the program was built from, for setting breakpoints before it stops anywhere.
  createEffect(
    () => [s.status(), s.epoch()] as const,
    ([status]) => {
      if (status === "idle") {
        setKnown([]);
        return;
      }
      loadSources().catch(() => setKnown([]));
    },
  );

  createEffect(path, (now) => {
    if (now === "") {
      setText(null);
      setFailure("");
      return;
    }
    if (text()?.path === now) {
      return;
    }
    // Files on a remote machine are not sent to the browser; only the debugger's answers are.
    if (s.connection.remote) {
      setText(null);
      setFailure(
        `${now} stays on the remote machine, so its text is not shown. The Disassembly pane shows the code that runs.`,
      );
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

  // Locals of the selected frame, for the inline hints.
  createEffect(
    () => [s.frame(), s.epoch()] as const,
    ([frame]) => {
      setLocals(new Map());
      if (!frame || s.status() !== "stopped") {
        return;
      }
      const load = async () => {
        const reply = await s.request("scopes", { frameId: frame.id });
        const scopes =
          isRecord(reply.body) && Array.isArray(reply.body.scopes) ? reply.body.scopes : [];
        const first = scopes.find((scope) => isRecord(scope) && scope.expensive !== true);
        if (!isRecord(first) || typeof first.variablesReference !== "number") {
          return;
        }
        const vars = await s.request("variables", { variablesReference: first.variablesReference });
        const list =
          isRecord(vars.body) && Array.isArray(vars.body.variables) ? vars.body.variables : [];
        const found = new Map<string, string>();
        for (const each of list) {
          if (isRecord(each) && typeof each.name === "string" && typeof each.value === "string") {
            found.set(each.name, each.value);
          }
        }
        if (s.frame() === frame) {
          setLocals(found);
        }
      };
      // No hints is fine when locals cannot be read.
      load().catch(() => {});
    },
  );

  const marks = createMemo(() => {
    const found = new Map<number, Mark>();
    for (const each of s.lines().get(path()) ?? []) {
      found.set(each.line, markOf(each));
    }
    return found;
  });

  const pc = () =>
    s.status() === "stopped" && framePath() === path() ? (s.frame()?.line ?? null) : null;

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
      const loaded = text();
      const stopped = pc();
      const focus = props.focus();
      const target =
        focus.src === path() && focus.line > 0 && focus.line !== stopped ? focus.line : null;
      const values =
        loaded && stopped !== null
          ? inlineValues(loaded.text.split("\n"), stopped, locals())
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
      return [editor(), text(), stopped ?? focus?.line ?? 0, own] as const;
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
            <Show when={path() !== "" && !known().some((each) => each.path === path())}>
              <option value={path()}>{fileName(path())}</option>
            </Show>
            <For each={known()}>{(each) => <option value={each.path}>{each.name}</option>}</For>
          </select>
        </label>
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
          {s.status() === "stopped"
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
