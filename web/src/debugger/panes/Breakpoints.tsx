import { createMemo, createSignal, For, Show } from "solid-js";

import { Button } from "../../ui/Button";
import { toast } from "../../ui/Toast";
import { DebugIcon } from "../Icon";
import type { DebugSession, LineBreakpoint, Watchpoint } from "../session";
import type { Focus } from "./Source";

import styles from "../panes.module.css";
import own from "./Breakpoints.module.css";

const fileName = (path: string) => path.split("/").at(-1) ?? path;

function Status(props: { verified: boolean; message: string; enabled: boolean }) {
  return (
    <Show when={props.enabled && !props.verified}>
      <span class={styles.warn}>{props.message || "not bound yet"}</span>
    </Show>
  );
}

export function BreakpointsPane(props: {
  session: DebugSession;
  setFocus: (focus: Focus) => void;
}) {
  const s = props.session;
  const off = () => !s.canControl();
  const [fn, setFn] = createSignal("");
  const [watched, setWatched] = createSignal("");
  const [access, setAccess] = createSignal<Watchpoint["accessType"]>("write");

  const lines = createMemo(() =>
    [...s.lines()].flatMap(([key, list]) => list.map((each) => ({ key, each }))),
  );
  const hits = (id: number | null) => (id === null ? 0 : (s.hits().get(id) ?? 0));

  const edit = (key: string, line: number, change: Partial<LineBreakpoint>) => {
    const source = s.sources().get(key);
    if (source) {
      s.editLine(source, line, change);
    }
  };

  const addFunction = (event: SubmitEvent) => {
    event.preventDefault();
    const name = fn().trim();
    if (name !== "") {
      s.addFunction(name);
      setFn("");
    }
  };

  const addWatch = (event: SubmitEvent) => {
    event.preventDefault();
    const expression = watched().trim();
    if (expression === "") {
      return;
    }
    s.watch(expression, access()).then(
      () => setWatched(""),
      (error: unknown) =>
        toast({ message: error instanceof Error ? error.message : String(error), tone: "err" }),
    );
  };

  const empty = () =>
    lines().length === 0 &&
    s.functions().length === 0 &&
    s.watchpoints().length === 0 &&
    s.instructions().length === 0 &&
    s.consoleBreakpoints().length === 0;

  return (
    <div class={[styles.pane, styles.scroll]}>
      <form class={styles.toolbar} onSubmit={addFunction}>
        <input
          class={[styles.input, styles.grow]}
          aria-label="Function to break in"
          placeholder="Break in function…"
          value={fn()}
          disabled={off()}
          onInput={(event) => setFn(event.currentTarget.value)}
        />
        <Button type="submit" disabled={off()}>
          <DebugIcon name="add" />
          Add
        </Button>
      </form>
      <form class={styles.toolbar} onSubmit={addWatch}>
        <input
          class={[styles.input, styles.grow]}
          aria-label="Expression to watch"
          placeholder="Expression…"
          value={watched()}
          disabled={off() || s.shownStatus() !== "stopped"}
          onInput={(event) => setWatched(event.currentTarget.value)}
        />
        <select
          class={styles.input}
          aria-label="Stop on"
          value={access()}
          disabled={off()}
          onChange={(event) => setAccess(event.currentTarget.value as Watchpoint["accessType"])}
        >
          <option value="write">writes</option>
          <option value="readWrite">reads and writes</option>
        </select>
        <Button type="submit" disabled={off() || s.shownStatus() !== "stopped"}>
          <DebugIcon name="add" />
          Watch
        </Button>
      </form>
      <Show when={empty()}>
        <p class={styles.empty}>No breakpoints. Click a line's gutter in Source, or press F9.</p>
      </Show>
      <ul class={styles.list} aria-label="Breakpoints">
        <For each={lines()}>
          {({ key, each }) => {
            const label = `${fileName(key)}:${each.line}`;
            return (
              <li class={own.item}>
                <div class={own.head}>
                  <input
                    type="checkbox"
                    aria-label={`Enable ${label}`}
                    checked={each.enabled}
                    disabled={off()}
                    onChange={(event) =>
                      edit(key, each.line, { enabled: event.currentTarget.checked })
                    }
                  />
                  <button
                    type="button"
                    class={[own.link, styles.mono]}
                    title={key}
                    onClick={() => props.setFocus({ src: key, line: each.line })}
                  >
                    {label}
                  </button>
                  <Status verified={each.verified} message={each.message} enabled={each.enabled} />
                  <span class={own.hits}>
                    <Show when={hits(each.id) > 0}>hit {hits(each.id)}×</Show>
                  </span>
                  <Button
                    variant="ghost"
                    title="Delete breakpoint"
                    aria-label={`Delete ${label}`}
                    disabled={off()}
                    onClick={() => {
                      const source = s.sources().get(key);
                      if (source) {
                        s.toggleLine(source, each.line);
                      }
                    }}
                  >
                    <DebugIcon name="close" />
                  </Button>
                </div>
                <div class={own.fields}>
                  <input
                    class={[styles.input, styles.mono]}
                    aria-label={`Condition for ${label}`}
                    placeholder="Condition"
                    value={each.condition}
                    disabled={off()}
                    onChange={(event) =>
                      edit(key, each.line, { condition: event.currentTarget.value.trim() })
                    }
                  />
                  <input
                    class={[styles.input, styles.mono]}
                    aria-label={`Hit count for ${label}`}
                    placeholder="Hit count (>= 3)"
                    title="Hit count, for example >= 3"
                    value={each.hitCondition}
                    disabled={off()}
                    onChange={(event) =>
                      edit(key, each.line, { hitCondition: event.currentTarget.value.trim() })
                    }
                  />
                </div>
              </li>
            );
          }}
        </For>
        <For each={s.functions()}>
          {(each) => (
            <li class={own.item}>
              <div class={own.head}>
                <input
                  type="checkbox"
                  aria-label={`Enable ${each.name}`}
                  checked={each.enabled}
                  disabled={off()}
                  onChange={(event) =>
                    s.editFunction(each.name, { enabled: event.currentTarget.checked })
                  }
                />
                <span class={styles.mono}>{each.name}()</span>
                <Status verified={each.verified} message={each.message} enabled={each.enabled} />
                <span class={own.hits}>
                  <Show when={hits(each.id) > 0}>hit {hits(each.id)}×</Show>
                </span>
                <Button
                  variant="ghost"
                  title="Delete breakpoint"
                  aria-label={`Delete ${each.name}`}
                  disabled={off()}
                  onClick={() => s.removeFunction(each.name)}
                >
                  <DebugIcon name="close" />
                </Button>
              </div>
              <div class={own.fields}>
                <input
                  class={[styles.input, styles.mono]}
                  aria-label={`Condition for ${each.name}`}
                  placeholder="Condition"
                  value={each.condition}
                  disabled={off()}
                  onChange={(event) =>
                    s.editFunction(each.name, { condition: event.currentTarget.value.trim() })
                  }
                />
              </div>
            </li>
          )}
        </For>
        <For each={s.instructions()}>
          {(each) => (
            <li class={[own.item, own.head]}>
              <span class={styles.mono}>{each.address}</span>
              <Status verified={each.verified} message={each.message} enabled />
              <span class={styles.grow} />
              <Button
                variant="ghost"
                title="Delete breakpoint"
                aria-label={`Delete ${each.address}`}
                disabled={off()}
                onClick={() => s.toggleInstruction(each.address)}
              >
                <DebugIcon name="close" />
              </Button>
            </li>
          )}
        </For>
        <For each={s.consoleBreakpoints()}>
          {(each) => {
            const srcPath = each.source?.path ?? "";
            const srcName = each.source?.name ?? (srcPath ? fileName(srcPath) : "");
            const hasLocation = srcName !== "" && each.line !== null;
            const label = hasLocation
              ? `${srcName}:${each.line}`
              : (each.address ?? (each.message || `#${each.id}`));
            const statusMessage =
              hasLocation || each.address !== null ? each.message : "not bound yet";
            return (
              <li class={[own.item, own.head]}>
                <span class={own.tag}>console</span>
                <Show
                  when={hasLocation && srcPath !== ""}
                  fallback={<span class={styles.mono}>{label}</span>}
                >
                  <button
                    type="button"
                    class={[own.link, styles.mono]}
                    title={srcPath}
                    onClick={() => props.setFocus({ src: srcPath, line: each.line ?? 0 })}
                  >
                    {label}
                  </button>
                </Show>
                <Status verified={each.verified} message={statusMessage} enabled />
                <span class={own.hits}>
                  <Show when={hits(each.id) > 0}>hit {hits(each.id)}×</Show>
                </span>
                <Button
                  variant="ghost"
                  title="Delete breakpoint"
                  aria-label={`Delete ${label}`}
                  disabled={off()}
                  onClick={() => s.removeConsoleBreakpoint(each.id)}
                >
                  <DebugIcon name="close" />
                </Button>
              </li>
            );
          }}
        </For>
        <For each={s.watchpoints()}>
          {(each) => (
            <li class={[own.item, own.head]}>
              <span class={own.tag}>watch</span>
              <span class={styles.mono}>{each.label}</span>
              <span class={styles.subtle}>
                {each.accessType === "write" ? "writes" : "reads and writes"}
              </span>
              <Status verified={each.verified} message={each.message} enabled />
              <span class={own.hits}>
                <Show when={hits(each.id) > 0}>hit {hits(each.id)}×</Show>
              </span>
              <Button
                variant="ghost"
                title="Delete watchpoint"
                aria-label={`Delete watch ${each.label}`}
                disabled={off()}
                onClick={() => s.unwatch(each.dataId)}
              >
                <DebugIcon name="close" />
              </Button>
            </li>
          )}
        </For>
      </ul>
    </div>
  );
}
