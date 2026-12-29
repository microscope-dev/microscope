import { createEffect, createMemo, createSignal, onSettled, Show, untrack } from "solid-js";

import { isRecord } from "../../api";
import type { DebugSession, Frame, LineBreakpoint } from "../session";
import { SourceBar, SidePanel, Picker } from "../source/Browser";
import type { Mark, SourceEditor } from "../source/codemirror";
import { basename } from "../source/finder";
import type { Navigation } from "../source/navigation";

import styles from "../panes.module.css";
import own from "../source/Browser.module.css";

/** The file and line a page shows, kept in the URL so a link opens the same place. */
export interface Focus {
  src: string;
  line: number;
}

/** Reads a file through the local server; the error says why it cannot be shown. */
export async function fetchSource(path: string, signal?: AbortSignal): Promise<string> {
  // Only the adapter can resolve a relative path recorded at build time.
  if (!path.startsWith("/")) throw new Error("Source path could not be resolved: " + path);
  const url = `/api/source${path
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

export function createLocals(s: DebugSession) {
  const [locals, setLocals] = createSignal<Locals | null>(null);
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
        const reply = await s.read("scopes", { frameId: frame.id });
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
            s.read("variables", { variablesReference: scope.variablesReference }),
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

  return locals;
}
interface Props {
  id: string;
  session: DebugSession;
  nav: Navigation;
  locals: ReturnType<typeof createLocals>;
}

export function SourcePane(props: Props) {
  const { nav, id, session } = props;
  const path = () => nav.path(id);
  const [search, setSearch] = createSignal("");
  const [miss, setMiss] = createSignal(false);
  const find = (back = false) => setMiss(!(nav.view(id)?.editor?.find(search(), back) ?? false));
  const dismiss = () => {
    nav.setFind(null);
    nav.view(id)?.editor?.focus();
  };
  const preview = () => ((nav.picker() ?? nav.panel())?.id === id ? nav.preview() : null);
  return (
    <div class={own.source}>
      <SourceBar nav={nav} id={id} />
      <div class={own.body}>
        <Show when={nav.panel()?.id === id || !path()}>
          <SidePanel nav={nav} id={id} control={session.canControl()} />
        </Show>
        <div class={own.reading}>
          <Show when={!path() && !preview()}>
            <div class={own.empty}>
              <strong>Open a source file</strong>
              <button type="button" onClick={() => nav.openPicker("", id)}>
                Open file…
              </button>
              <p>
                {nav.files().length > 0
                  ? "Click a line’s gutter to set a breakpoint."
                  : "Start to load scripts or inspect the program in Disassembly."}
              </p>
            </div>
          </Show>
          <Show when={path() !== ""}>
            <div class={own.layer} hidden={Boolean(preview())}>
              <Show when={nav.find()?.id === id}>
                <form
                  class={own.find}
                  onSubmit={(e) => {
                    e.preventDefault();
                    find();
                  }}
                >
                  <input
                    aria-label="Find in file"
                    placeholder="Find in file"
                    value={search()}
                    ref={(input) => {
                      requestAnimationFrame(() => {
                        input.focus();
                        input.select();
                      });
                    }}
                    onInput={(e) => {
                      setSearch(e.currentTarget.value);
                      setMiss(false);
                    }}
                    onKeyDown={(e) => {
                      if (e.key === "Escape") dismiss();
                      if (e.key === "Enter" && e.shiftKey) {
                        e.preventDefault();
                        find(true);
                      }
                    }}
                  />
                  <Show when={miss()}>No match</Show>
                  <button type="button" onClick={() => find(true)}>
                    Previous
                  </button>
                  <button type="submit">Next</button>
                  <button type="button" aria-label="Close find" onClick={dismiss}>
                    ×
                  </button>
                </form>
              </Show>
              <Editor {...props} preview={false} />
            </div>
          </Show>
          <Show when={preview()}>
            <div class={own.layer}>
              <Editor {...props} preview={true} />
            </div>
          </Show>
        </div>
      </div>
      <Show when={nav.picker()?.id === id}>
        <Picker nav={nav} id={id} control={session.canControl()} />
      </Show>
    </div>
  );
}

function Editor(props: Props & { preview: boolean }) {
  const { nav, id, session: s, preview } = props;
  const [editor, setEditor] = createSignal<SourceEditor | null>(null);
  const [loaded, setLoaded] = createSignal<{ path: string; text: string } | null>(null);
  const [failure, setFailure] = createSignal("");
  const [hints, setHints] = createSignal<Set<number>>(new Set());
  const place = createMemo(() => {
    const hit = preview ? nav.preview() : null;
    return hit ? { src: hit.path, line: hit.line, column: hit.column ?? 0 } : nav.view(id)?.place;
  });
  const path = createMemo(() => place()?.src ?? "");
  const ready = () => (loaded()?.path === path() ? loaded() : null);
  const pc = () =>
    s.shownFrame()?.source?.path === path() ? (s.shownFrame()?.line ?? null) : null;
  const lines = () => s.lines().get(path()) ?? [];
  const marks = createMemo(() => {
    const found = new Map<number, Mark>();
    for (const bp of s.consoleBreakpoints())
      if (bp.source?.path === path() && bp.line !== null)
        found.set(bp.line, bp.verified ? "bound" : "pending");
    for (const bp of lines()) found.set(bp.boundLine ?? bp.line, markOf(bp));
    return found;
  });
  const toggle = (line: number) => {
    if (!s.canControl() || !ready()) return;
    const current = path();
    if (preview) {
      nav.dismiss(false);
      nav.jump({ path: current, line }, false, id);
    } else nav.pin(id);
    const existing = lines().find((bp) => bp.line === line || bp.boundLine === line);
    const consoleBp = s
      .consoleBreakpoints()
      .find((bp) => bp.source?.path === current && bp.line === line);
    if (!existing && consoleBp) {
      s.removeConsoleBreakpoint(consoleBp.id);
      return;
    }
    s.toggleLine({ path: current, name: basename(current) }, existing?.line ?? line);
  };
  let host: HTMLDivElement | undefined;
  onSettled(() => {
    let gone = false;
    let instance: SourceEditor | undefined;
    import("../source/codemirror")
      .then(({ createSourceEditor }) => {
        if (!host || gone) return;
        instance = createSourceEditor(host, {
          label: "Source",
          onToggle: toggle,
          onCursor: (line) => {
            if (!preview && ready()) nav.cursor(id, line);
          },
          ...(!preview && untrack(s.canControl)
            ? {
                onSymbol: (at, e, menu) => {
                  if (ready()) nav.symbolMouse(id, at, e, menu);
                },
              }
            : {}),
        });
        setEditor(instance);
        return instance;
      })
      .catch((err: unknown) => setFailure(String(err)));
    return () => {
      gone = true;
      instance?.destroy();
    };
  });
  createEffect(path, (src) => {
    let live = true;
    setLoaded(null);
    setFailure("");
    setHints(new Set<number>());
    if (!src) return;
    nav
      .read(src)
      .then((text) => {
        if (live) setLoaded({ path: src, text });
        return text;
      })
      .catch((error: unknown) => {
        if (live) setFailure(error instanceof Error ? error.message : String(error));
      });
    return () => {
      live = false;
    };
  });
  createEffect(
    () => [editor(), ready()] as const,
    ([view, data]) => {
      if (!view || !data) return;
      view.setText(data.text, data.path);
      if (preview) return;
      const v = untrack(() => nav.view(id));
      if (v) v.editor = view;
      let live = true;
      if (untrack(s.canControl))
        s.request("breakpointLocations", {
          source: { path: data.path },
          line: 1,
          endLine: Math.min(100000, data.text.split("\n").length),
        })
          .then(({ body }) => {
            if (live && isRecord(body) && Array.isArray(body.breakpoints))
              setHints(
                new Set(
                  body.breakpoints.flatMap((b) =>
                    isRecord(b) && typeof b.line === "number" ? [b.line] : [],
                  ),
                ),
              );
            return body;
          })
          .catch(() => {});
      return () => {
        live = false;
        if (v?.editor === view) delete v.editor;
      };
    },
  );
  createEffect(
    () => [editor(), ready(), place()] as const,
    ([view, data, target]) => {
      if (!view || !data || !target) return;
      if ("snapshot" in target && target.snapshot) view.restore(target.snapshot);
      else view.reveal(Math.max(1, target.line), target.column);
      // A pending file read can finish after the reader has started typing.
      if (
        "focus" in target &&
        target.focus &&
        untrack(nav.current) === id &&
        !untrack(nav.picker) &&
        !(document.activeElement instanceof HTMLInputElement)
      )
        view.focus();
    },
  );
  createEffect(
    () => {
      const data = ready();
      const frame = s.shownFrame();
      const read = props.locals();
      const stopped = pc();
      const line = preview ? place()?.line : nav.view(id)?.line;
      const target = line && line !== stopped ? line : null;
      const values =
        data && stopped && frame && read && sameFunction(read.of, frame)
          ? inlineValues(data.text.split("\n"), stopped, read.values, read.startLine)
          : new Map<number, string>();
      return {
        view: editor(),
        data,
        state: { pc: stopped, target, marks: marks(), values, hints: hints() },
      };
    },
    ({ view, data, state }) => {
      if (view && data) view.setState(state);
    },
  );
  const relocated = () => lines().find((bp) => bp.boundLine && bp.boundLine !== bp.line);
  return (
    <>
      <Show when={failure()}>
        <p class={[styles.empty, styles.error]} role="alert">
          {failure()}
        </p>
        <Show when={s.canControl() && !preview}>
          <button type="button" onClick={() => void nav.locate(id)}>
            Locate source…
          </button>
        </Show>
      </Show>
      <Show when={!failure() && !ready()}>
        <p class={styles.empty}>Opening {basename(path())}…</p>
      </Show>
      <Show when={relocated()}>
        {(bp) => (
          <button
            type="button"
            onClick={() => nav.jump({ path: path(), line: bp().boundLine ?? bp().line }, false, id)}
          >
            Breakpoint at {bp().line} bound at line {bp().boundLine}
          </button>
        )}
      </Show>
      <div
        ref={(el) => {
          host = el;
        }}
        class={styles.scroll}
        hidden={!ready()}
        data-source={ready()?.path ?? ""}
      />
    </>
  );
}
