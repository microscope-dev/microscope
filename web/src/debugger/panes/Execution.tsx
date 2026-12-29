import { createEffect, createMemo, createSignal, For, Show } from "solid-js";

import { Button } from "../../ui/Button";
import { type DebugSession, frameWhere, leadingSubtleCount, type Thread } from "../session";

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
  // A control stays lit through a quick step, when a click does nothing, but does not claim to work.
  const state = (control: keyof typeof s.can) => {
    const offered = s.offered[control]();
    const busy = offered && !s.can[control]() ? "true" : undefined;
    return { disabled: !offered, "aria-busy": busy, "aria-disabled": busy } as const;
  };
  return (
    <div class={styles.run} role="toolbar" aria-label="Run controls">
      <Show when={s.status() === "loaded"}>
        <Button variant="primary" {...state("start")} onClick={s.run.start}>
          Start
        </Button>
      </Show>
      <Show when={s.offered.again()}>
        <Button variant="primary" {...state("again")} onClick={s.run.again} title="Run again (F5)">
          Run again
        </Button>
      </Show>
      <Show when={s.status() !== "loaded" && !s.offered.again()}>
        <Button
          variant="primary"
          {...state("continue")}
          onClick={s.run.continue}
          title="Continue (F5)"
        >
          Continue
        </Button>
      </Show>
      <Button {...state("pause")} onClick={s.run.pause} title="Pause (F6)">
        Pause
      </Button>
      <Button {...state("step")} onClick={() => s.run.step("next")} title="Step over (F10)">
        Step over
      </Button>
      <Button {...state("step")} onClick={() => s.run.step("stepIn")} title="Step into (F11)">
        Step into
      </Button>
      <Button {...state("step")} onClick={() => s.run.step("stepOut")} title="Step out (Shift+F11)">
        Step out
      </Button>
      <Show when={s.core()}>
        <span class={styles.subtle}>Core dump: read only</span>
      </Show>
      <label class={styles.subtle}>
        <input
          type="checkbox"
          checked={s.granularity() === "instruction"}
          disabled={!s.canControl() || s.core()}
          onChange={(event) =>
            s.setGranularity(event.currentTarget.checked ? "instruction" : "line")
          }
        />{" "}
        By instruction
      </label>
      <Show
        when={s.status() !== "ended"}
        fallback={
          <Button
            {...state("stop")}
            onClick={s.run.stop}
            title="Close this program, to debug another (Shift+F5)"
          >
            Close
          </Button>
        }
      >
        <Button {...state("restart")} onClick={s.run.restart} title="Restart (Ctrl+Shift+F5)">
          Restart
        </Button>
        <Button variant="danger" {...state("stop")} onClick={s.run.stop} title="Stop (Shift+F5)">
          Stop
        </Button>
      </Show>
      <Show when={s.ending()}>{(how) => <strong class={styles.ending}>{how()}</strong>}</Show>
    </div>
  );
}

const notStopped = (s: DebugSession) =>
  s.shownStatus() === "running"
    ? "Running. Pause to see where it is."
    : s.shownStatus() === "loaded"
      ? "Loaded. Start the program to see its stack."
      : s.shownStatus() === "idle"
        ? "No program loaded."
        : s.shownStatus() === "ended"
          ? "The program ended."
          : "";

export function CallStack(props: { session: DebugSession }) {
  const s = props.session;
  const leading = createMemo(() => leadingSubtleCount(s.frames()));
  const [expanded, setExpanded] = createSignal(false);
  createEffect(
    () => [s.epoch(), s.threadId()] as const,
    () => {
      setExpanded(false);
    },
  );
  createEffect(
    () => s.frameIndex() < leading(),
    (inside) => {
      if (inside) {
        setExpanded(true);
      }
    },
  );
  const visible = createMemo(() => {
    const all = s.frames();
    const start = expanded() ? 0 : leading();
    return all.slice(start).map((frame, offset) => ({ frame, index: start + offset }));
  });
  return (
    <div class={styles.pane}>
      <Show
        when={s.shownFrame() !== null}
        fallback={<p class={styles.empty}>{notStopped(s) || "Loading the stack…"}</p>}
      >
        <ol class={[styles.list, styles.scroll]} aria-label="Call stack">
          <Show when={leading() > 0}>
            <li>
              <button
                type="button"
                class={[styles.row, styles.subtle]}
                aria-expanded={expanded() ? "true" : "false"}
                onClick={() => setExpanded((now) => !now)}
              >
                <span class={styles.mono}>{expanded() ? "▾" : "▸"}</span>
                <span class={styles.grow}>
                  {expanded()
                    ? `Hide ${leading()} runtime ${leading() === 1 ? "frame" : "frames"}`
                    : `${leading()} runtime ${leading() === 1 ? "frame" : "frames"} hidden`}
                </span>
              </button>
            </li>
          </Show>
          <For each={visible()}>
            {(item) => (
              <li>
                <button
                  type="button"
                  class={[styles.row, item.frame.subtle ? styles.subtle : undefined]}
                  aria-current={item.index === s.frameIndex() ? "true" : undefined}
                  onClick={() => s.selectFrame(item.index)}
                >
                  <span class={[styles.mono, styles.subtle]}>#{item.index}</span>
                  <span class={styles.grow}>{frameWhere(item.frame)}</span>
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
        when={s.shownStatus() === "stopped" && shown().length > 0}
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
    () => {
      scroller?.scrollTo({ top: scroller.scrollHeight });
    },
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
