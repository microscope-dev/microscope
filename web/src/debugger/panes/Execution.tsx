import { createEffect, createMemo, createSignal, For, Show } from "solid-js";

import { Button } from "../../ui/Button";
import { DebugIcon } from "../Icon";
import {
  type DebugSession,
  frameLocation,
  frameWhere,
  leadingSubtleCount,
  type Thread,
} from "../session";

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
        <Button variant="primary" {...state("start")} onClick={s.run.start} title="Start (F5)">
          <DebugIcon name="play" />
          <span>Start</span>
        </Button>
      </Show>
      <Show when={s.offered.again()}>
        <Button variant="primary" {...state("again")} onClick={s.run.again} title="Start (F5)">
          <DebugIcon name="play" />
          <span>Start</span>
        </Button>
      </Show>
      <Show when={s.status() !== "loaded" && !s.offered.again()}>
        <Button
          variant="primary"
          {...state("continue")}
          onClick={s.run.continue}
          title="Continue (F5)"
        >
          <DebugIcon name="play" />
          <span>Continue</span>
        </Button>
      </Show>
      <Button {...state("pause")} onClick={s.run.pause} title="Pause (F6)">
        <DebugIcon name="pause" />
        <span>Pause</span>
      </Button>
      <Button {...state("step")} onClick={() => s.run.step("next")} title="Step over (F10)">
        <DebugIcon name="next" />
        <span>Step over</span>
      </Button>
      <Button {...state("step")} onClick={() => s.run.step("stepIn")} title="Step into (F11)">
        <DebugIcon name="into" />
        <span>Step into</span>
      </Button>
      <Button {...state("step")} onClick={() => s.run.step("stepOut")} title="Step out (Shift+F11)">
        <DebugIcon name="out" />
        <span>Step out</span>
      </Button>
      <Show when={s.core()}>
        <span class={styles.subtle}>Core dump: read only</span>
      </Show>
      <Show when={s.status() !== "ended"}>
        <Button {...state("restart")} onClick={s.run.restart} title="Restart (Ctrl+Shift+F5)">
          <DebugIcon name="restart" />
          <span>Restart</span>
        </Button>
        <Button variant="danger" {...state("stop")} onClick={s.run.stop} title="Stop (Shift+F5)">
          <DebugIcon name="stop" />
          <span>Stop</span>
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
                <DebugIcon name={expanded() ? "down" : "forward"} />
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
                  title={frameWhere(item.frame)}
                  onClick={() => s.selectFrame(item.index)}
                >
                  <span class={styles.index}>#{item.index}</span>
                  <span class={[styles.grow, styles.mono]}>{item.frame.name}</span>
                  <Show when={frameLocation(item.frame)}>
                    {(where) => (
                      <span class={styles.location}>
                        <span class="visually-hidden"> at </span>
                        {where()}
                      </span>
                    )}
                  </Show>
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

// The debugger puts the thread or task number in the name and appends any stop
// reason or activity after an em dash. Keep that detail visible on long names.
function ThreadLabel(props: { name: string }) {
  const separator = " — ";
  const split = () => props.name.indexOf(separator);
  return (
    <>
      <span class={[styles.grow, styles.mono]}>
        {split() < 0 ? props.name : props.name.slice(0, split())}
      </span>
      <Show when={split() >= 0}>
        <span class={styles.detail}>
          <span class="visually-hidden">{separator}</span>
          {props.name.slice(split() + separator.length)}
        </span>
      </Show>
    </>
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
                  title={thread.name}
                  onClick={() => s.selectThread(thread.id)}
                >
                  <DebugIcon name={props.kind} />
                  <ThreadLabel name={thread.name} />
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
