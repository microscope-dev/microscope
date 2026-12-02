import { createEffect, createMemo, For, Show } from "solid-js";

import { Button } from "../../ui/Button";
import { type DebugSession, frameWhere, type Thread } from "../session";

import styles from "../panes.module.css";

const REASONS: Record<string, string> = {
  breakpoint: "Breakpoint",
  "function breakpoint": "Function breakpoint",
  "data breakpoint": "Watchpoint",
  step: "Step",
  pause: "Paused",
  entry: "Entry",
  exception: "Exception",
  signal: "Signal",
  goto: "Jump",
};

const reasonText = (reason: string) => REASONS[reason] ?? reason;

/** Continue, pause, and step. Keys follow the usual debuggers: F5, F6, F10, F11, Shift+F11. */
export function RunToolbar(props: { session: DebugSession }) {
  const s = props.session;
  const stopped = () => s.status() === "stopped";
  const running = () => s.status() === "running";
  const loaded = () => s.status() === "loaded";
  // A core dump cannot run, so only Stop (which closes it) stays on.
  const off = () => !s.canControl() || s.core();
  return (
    <div class={styles.toolbar} role="toolbar" aria-label="Run controls">
      <Show when={loaded()}>
        <Button variant="primary" disabled={off()} onClick={s.run.start}>
          Start
        </Button>
      </Show>
      <Show when={!loaded()}>
        <Button
          variant="primary"
          disabled={off() || !stopped()}
          onClick={s.run.continue}
          title="Continue (F5)"
        >
          Continue
        </Button>
      </Show>
      <Button disabled={off() || !running()} onClick={s.run.pause} title="Pause (F6)">
        Pause
      </Button>
      <Button
        disabled={off() || !stopped()}
        onClick={() => s.run.step("next")}
        title="Step over (F10)"
      >
        Step over
      </Button>
      <Button
        disabled={off() || !stopped()}
        onClick={() => s.run.step("stepIn")}
        title="Step into (F11)"
      >
        Step into
      </Button>
      <Button
        disabled={off() || !stopped()}
        onClick={() => s.run.step("stepOut")}
        title="Step out (Shift+F11)"
      >
        Step out
      </Button>
      <Show when={s.core()}>
        <span class={styles.subtle}>Core dump: read only</span>
      </Show>
      <label class={styles.subtle}>
        <input
          type="checkbox"
          checked={s.granularity() === "instruction"}
          onChange={(event) =>
            s.setGranularity(event.currentTarget.checked ? "instruction" : "line")
          }
        />{" "}
        By instruction
      </label>
      <Button
        variant="ghost"
        disabled={off() || s.status() === "idle"}
        onClick={s.run.restart}
        title="Restart (Ctrl+Shift+F5)"
      >
        Restart
      </Button>
      <Button
        variant="danger"
        disabled={!s.canControl() || s.status() === "idle"}
        onClick={s.run.stop}
        title="Stop (Shift+F5)"
      >
        Stop
      </Button>
    </div>
  );
}

const notStopped = (s: DebugSession) =>
  s.status() === "running"
    ? "Running. Pause to see where it is."
    : s.status() === "loaded"
      ? "Loaded. Start the program to see its stack."
      : s.status() === "idle"
        ? "No program loaded."
        : s.status() === "ended"
          ? "The program ended."
          : "";

export function CallStack(props: { session: DebugSession }) {
  const s = props.session;
  return (
    <div class={styles.pane}>
      <Show
        when={s.status() === "stopped" && s.frames().length > 0}
        fallback={<p class={styles.empty}>{notStopped(s) || "Loading the stack…"}</p>}
      >
        <ol class={[styles.list, styles.scroll]} aria-label="Call stack">
          <For each={s.frames()}>
            {(frame, index) => (
              <li>
                <button
                  type="button"
                  class={[styles.row, frame.subtle ? styles.subtle : undefined]}
                  aria-current={index() === s.frameIndex() ? "true" : undefined}
                  onClick={() => s.selectFrame(index())}
                >
                  <span class={[styles.mono, styles.subtle]}>#{index()}</span>
                  <span class={styles.grow}>{frameWhere(frame)}</span>
                </button>
              </li>
            )}
          </For>
        </ol>
      </Show>
    </div>
  );
}

export function Stops(props: { session: DebugSession }) {
  const s = props.session;
  return (
    <div class={styles.pane}>
      <Show when={s.stops().length > 0} fallback={<p class={styles.empty}>No stops yet.</p>}>
        <ol class={[styles.list, styles.scroll]} aria-label="Stop history">
          <For each={s.stops()}>
            {(stop) => (
              <li class={styles.row}>
                <span class={[styles.mono, styles.subtle]}>{stop.at.toLocaleTimeString()}</span>
                <span>{reasonText(stop.reason)}</span>
                <span class={[styles.grow, styles.subtle]}>{stop.where || stop.description}</span>
              </li>
            )}
          </For>
        </ol>
      </Show>
    </div>
  );
}

function ThreadList(props: { session: DebugSession; kind: Thread["kind"]; label: string }) {
  const s = props.session;
  const shown = createMemo(() => s.threads().filter((thread) => thread.kind === props.kind));
  const empty = () =>
    notStopped(s) ||
    (props.kind === "task"
      ? "No runtime tasks. Tokio, Go, and Node tasks show here."
      : "No threads.");
  return (
    <div class={styles.pane}>
      <Show
        when={s.status() === "stopped" && shown().length > 0}
        fallback={<p class={styles.empty}>{empty()}</p>}
      >
        <ul class={[styles.list, styles.scroll]} aria-label={props.label}>
          <For each={shown()}>
            {(thread) => (
              <li>
                <button
                  type="button"
                  class={styles.row}
                  aria-current={thread.id === s.threadId() ? "true" : undefined}
                  onClick={() => s.selectThread(thread.id)}
                >
                  <span class={[styles.mono, styles.subtle]}>{thread.id}</span>
                  <span class={styles.grow}>{thread.name}</span>
                </button>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}

export const Threads = (props: { session: DebugSession }) => (
  <ThreadList session={props.session} kind="thread" label="Threads" />
);

export const Tasks = (props: { session: DebugSession }) => (
  <ThreadList session={props.session} kind="task" label="Async tasks" />
);

export function Output(props: { session: DebugSession }) {
  const s = props.session;
  let scroller: HTMLPreElement | undefined;
  // Follow new output, the way a terminal does.
  createEffect(
    () => s.output().length,
    () => scroller?.scrollTo({ top: scroller.scrollHeight }),
  );
  return (
    <div class={styles.pane}>
      <div class={styles.toolbar}>
        <span class={[styles.grow, styles.subtle]}>{s.output().length} lines</span>
        <Button variant="ghost" onClick={s.clearOutput}>
          Clear
        </Button>
      </div>
      <pre
        ref={(element) => {
          scroller = element;
        }}
        class={[styles.scroll, styles.mono]}
        style={{ margin: 0, padding: "var(--space-2)", "white-space": "pre-wrap" }}
        aria-label="Program output"
        role="log"
        // A scrolling region needs keyboard focus so it can be scrolled without a mouse.
        // oxlint-disable-next-line jsx-a11y/no-noninteractive-tabindex
        tabindex="0"
      >
        <For each={s.output()}>
          {(line) => (
            <span class={line.category === "stderr" ? styles.error : undefined}>{line.text}</span>
          )}
        </For>
      </pre>
    </div>
  );
}
