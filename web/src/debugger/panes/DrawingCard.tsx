import { createEffect, createMemo, createSignal, For, onSettled, Show, untrack } from "solid-js";

import { themeVersion } from "../../charts/theme";
import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import { Button } from "../../ui/Button";
import { uniqueId } from "../../ui/focus";
import { assert } from "../../visualize/assert";
import { type Card, partPath } from "../../visualize/cards";
import { DecodeError, type DrawReply, readDraw, type RendererInfo } from "../../visualize/decode";
import { buildVisualization } from "../../visualize/draw";
import type { Pin } from "../../visualize/pins";
import type { Outcome, RendererCode } from "../../visualize/sandbox";
import { type InputRows, inputRows } from "../../visualize/table";
import { closeImages, VisualizationError, validate } from "../../visualize/visualization";
import type { DebugSession } from "../session";
import {
  type At,
  errorMessage,
  type History,
  type Job,
  originLabel,
  outcomeProblem,
  releaseSandbox,
  sandbox,
  selectedInput,
  type Shown,
  useDrawQueue,
} from "./drawController";
import { keepInView } from "./keepInView";
import { LiveDrawing, type LiveJob } from "./LiveDrawing";

import panes from "../panes.module.css";
import styles from "./Drawings.module.css";

export interface CardContext {
  /** Whether the card with this key was just pinned, once. */
  revealed: (key: string) => boolean;
  session: DebugSession;
  at: () => At | null;
  history: History;
  source: (renderer: RendererInfo) => Promise<RendererCode>;
  pin: (pin: Pin) => void;
  unpin: (pin: Pin) => void;
  repin: (pin: Pin, renderer: string) => void;
}

export function DrawingCard(props: { card: Card; context: CardContext }) {
  const context = untrack(() => props.context);
  const s = context.session;
  const id = uniqueId("drawing");
  let holder: HTMLElement | undefined;
  let body: HTMLDivElement | undefined;
  const [visible, setVisible] = createSignal(false);
  const [tab, setTab] = createSignal<string | null>(null);
  const [selected, setSelected] = createSignal<{
    path: string;
    text: string;
    epoch: number;
  } | null>(null);
  const [table, setTable] = createSignal(false);
  const liveJobs = new WeakMap<Job, LiveJob>();

  const renderer = createMemo(() => {
    const { offered, pin } = props.card;
    if (offered === null) {
      assert(pin !== null, "a card no view offers is a pin");
      return pin.renderer;
    }
    const wanted = tab() ?? pin?.renderer ?? null;
    return wanted !== null && offered.includes(wanted) ? wanted : (offered[0] ?? null);
  });

  const shownFor = (job: Job, outcome: Outcome): Shown => {
    const { epoch, inputs } = job;
    const failed = outcomeProblem(outcome);
    if (failed !== null) {
      return { epoch, problem: failed, inputs };
    }
    if (outcome.kind === "live") {
      let live = liveJobs.get(job);
      if (live === undefined) {
        live = {
          stop: epoch,
          source: job.source,
          inputs,
          paths: job.paths,
          previous: context.history.before(job.key, epoch),
        };
        liveJobs.set(job, live);
      }
      context.history.remember(job.key, epoch, inputs);
      return { epoch, live, renderer: job.renderer, inputs };
    }
    assert(outcome.kind === "visualization", `draw outcome ${outcome.kind} unhandled`);
    try {
      const visualization = validate(outcome.visualization);
      context.history.remember(job.key, epoch, inputs);
      return { epoch, visualization, renderer: job.renderer, inputs, paths: job.paths };
    } catch (error) {
      closeImages(outcome.visualization);
      return {
        epoch,
        problem:
          error instanceof VisualizationError
            ? `${job.renderer.name}.js returned a visualization the page cannot show: ${error.message}`
            : String(error),
        inputs,
      };
    }
  };

  const { shown, busy, draw, fail } = useDrawQueue({
    id,
    holder: () => holder ?? null,
    body: () => body ?? null,
    shownFor,
    history: context.history,
  });

  const ask = createMemo(() => {
    const now = context.at();
    const name = renderer();
    return now !== null && name !== null
      ? { now, name, path: props.card.path, theme: themeVersion() }
      : null;
  });
  let asked: ReturnType<typeof ask> = null;

  // Asks the server for the inputs, then the sandbox for the drawing, whenever the stop, the
  // renderer, the views, or the theme change while the card is on screen. A card that scrolls
  // away keeps the drawing it already asked for.
  createEffect(
    () => {
      const wanted = ask();
      return visible() || wanted === asked ? wanted : null;
    },
    (wanted) => {
      if (wanted === null) {
        return;
      }
      asked = wanted;
      const { now, name, path } = wanted;
      let gone = false;
      const run = async () => {
        let reply: DrawReply;
        try {
          const answer = await s.request("microscope/draw", {
            frameId: now.frameId,
            expression: path,
            renderer: name,
          });
          reply = readDraw(answer.body, answer.bytes ?? new Uint8Array());
        } catch (error) {
          if (!gone) {
            fail(
              now.epoch,
              error instanceof DecodeError ? `Cannot draw: ${error.message}` : errorMessage(error),
            );
          }
          return;
        }
        if (gone) {
          return;
        }
        if (reply.kind === "problem") {
          fail(now.epoch, `Cannot draw: ${reply.problem}`);
          return;
        }
        let code: RendererCode;
        try {
          code = await context.source(reply.renderer);
        } catch (error) {
          if (!gone) {
            fail(now.epoch, `Cannot load renderer ${reply.renderer.name}: ${errorMessage(error)}`);
          }
          return;
        }
        if (!gone) {
          draw({
            epoch: now.epoch,
            key: `${path}~${reply.renderer.name}`,
            source: code,
            renderer: reply.renderer,
            inputs: reply.inputs,
            paths: reply.paths,
          });
        }
      };
      run().catch(() => {});
      return () => {
        gone = true;
      };
    },
  );

  onSettled(() => {
    const element = holder;
    assert(element !== undefined, "a drawing card mounted without its element");
    const observer = new IntersectionObserver((entries) => {
      setVisible(entries.some((entry) => entry.isIntersecting));
    });
    observer.observe(element);
    const release = context.revealed(untrack(() => props.card.key)) ? keepInView(element) : null;
    return () => {
      release?.();
      observer.disconnect();
      releaseSandbox(id);
    };
  });

  const visualization = createMemo(() => {
    const current = shown();
    return current && "visualization" in current ? current.visualization : null;
  });

  createEffect(visualization, (now) => {
    const element = body;
    assert(element !== undefined, "a drawing card mounted without its body");
    element.replaceChildren();
    if (now) {
      element.append(buildVisualization(now, (path) => select(path)));
    }
  });

  const select = (part: string) => {
    const current = shown();
    if (!current || "problem" in current || current.epoch !== context.at()?.epoch) return;
    const paths = "live" in current ? current.live.paths : current.paths;
    const text = selectedInput(current.inputs, paths, part);
    if (text !== undefined)
      setSelected({ path: partPath(props.card.path, part), text, epoch: current.epoch });
  };
  // A part belongs to the stop it was chosen at; at the next one its frame is gone.
  const part = createMemo(() => {
    const chosen = selected();
    return chosen !== null && chosen.epoch === context.at()?.epoch ? chosen : null;
  });

  const rows = createMemo(() => {
    const inputs = shown()?.inputs ?? null;
    return inputs === null ? null : inputRows(inputs);
  });

  const problem = createMemo(() => {
    const current = shown();
    return current && "problem" in current ? current.problem : null;
  });
  const liveJob = createMemo(() => {
    const current = shown();
    return current && "live" in current ? current.live : null;
  });
  const liveDigest = createMemo(() => liveJob()?.source.digest ?? null);
  const origin = createMemo(() => {
    const current = shown();
    return current && "renderer" in current ? current.renderer.origin : null;
  });
  const stale = createMemo(() => {
    const current = shown();
    const now = context.at();
    return current !== null && (now === null || current.epoch !== now.epoch);
  });
  const tabs = createMemo(() => {
    const { offered } = props.card;
    return offered !== null && offered.length > 1 ? offered : null;
  });

  const choose = (name: string) => {
    setTab(name);
    const { pin } = props.card;
    if (pin !== null && pin.renderer !== name) {
      context.repin(pin, name);
    }
  };
  const togglePin = () => {
    const { pin, path } = props.card;
    const name = renderer();
    if (pin !== null) {
      context.unpin(pin);
    } else if (name !== null) {
      context.pin({ path, renderer: name });
    }
  };

  const label = () =>
    props.card.offered === null
      ? `Drawing of ${props.card.path} as ${renderer() ?? ""}`
      : `Drawing of ${props.card.path}`;

  return (
    <section
      ref={(element) => {
        holder = element;
      }}
      class={[styles.card, stale() && styles.stale]}
      aria-label={label()}
      aria-busy={busy() ? "true" : "false"}
      data-epoch={shown()?.epoch ?? ""}
    >
      <header class={styles.head}>
        <span class={[styles.path, panes.mono]}>{props.card.path}</span>
        <Show when={tabs()} fallback={<span class={panes.subtle}>{renderer() ?? "…"}</span>}>
          {(names) => (
            <div class={styles.tabs} role="group" aria-label={`Renderers for ${props.card.path}`}>
              <For each={names()}>
                {(name) => (
                  <button
                    type="button"
                    class={styles.tab}
                    aria-pressed={name === renderer() ? "true" : "false"}
                    onClick={() => choose(name)}
                  >
                    {name}
                  </button>
                )}
              </For>
            </div>
          )}
        </Show>
        <Show when={origin()}>
          {(from) => <span class={panes.subtle}>{originLabel(from())}</span>}
        </Show>
        <span class={styles.end}>
          <Show when={rows()}>
            <Button
              variant="ghost"
              aria-pressed={table() ? "true" : "false"}
              onClick={() => setTable((open) => !open)}
            >
              Inputs
            </Button>
          </Show>
          <Show
            when={props.card.offered !== null}
            fallback={
              <Button variant="ghost" aria-label={`Remove ${props.card.path}`} onClick={togglePin}>
                Remove
              </Button>
            }
          >
            <Button
              variant="ghost"
              aria-pressed={props.card.pin === null ? "false" : "true"}
              aria-label={`Pin ${props.card.path}`}
              onClick={togglePin}
            >
              Pin
            </Button>
          </Show>
        </span>
      </header>
      <Show when={problem()}>
        {(text) => (
          <p class={styles.problem} role="alert">
            {text()}
          </p>
        )}
      </Show>
      <div
        ref={(element) => {
          body = element;
        }}
        class={styles.body}
        hidden={!visualization()}
      />
      <Show when={liveDigest()} keyed>
        {(_digest) => (
          <Show when={liveJob()}>
            {(job) => (
              <LiveDrawing
                card={id}
                job={job()}
                active={visible()}
                sandbox={sandbox}
                onSelect={select}
              />
            )}
          </Show>
        )}
      </Show>
      <Show when={visualization()?.caption}>
        {(caption) => <p class={styles.caption}>{caption()}</p>}
      </Show>
      <Show when={!shown()}>
        <p class={styles.wait}>
          {context.at() === null ? "Waiting for the program to stop." : "Drawing…"}
        </p>
      </Show>
      <Show when={table() ? rows() : null}>
        {(current) => <InputTable rows={current()} path={props.card.path} />}
      </Show>
      <Show when={part()}>
        {(chosen) => (
          <div class={styles.selected} role="region" aria-label={`Part ${chosen().path}`}>
            <span class={[panes.mono, styles.path]}>{chosen().path}</span>
            <output class={panes.mono}>{chosen().text}</output>
            <Button variant="ghost" aria-label="Close part" onClick={() => setSelected(null)}>
              Close
            </Button>
          </div>
        )}
      </Show>
    </section>
  );
}

const INPUT_COLUMNS = (rows: InputRows): Column<number>[] => [
  {
    id: "path",
    label: "path",
    value: (index) => rows.cell(index)[0],
    width: "minmax(120px, 2fr)",
  },
  {
    id: "value",
    label: "value",
    value: (index) => rows.cell(index)[1],
    format: (_, index) => rows.row(index)[1],
    width: "minmax(80px, 1fr)",
  },
];

/** At most this many inputs show in the table; bulk bytes can hold tens of millions. */
export const MOST_INPUT_ROWS = 100_000;

/** The renderer's inputs as text: the drawing's accessible form, and its data to export. */
export function InputTable(props: { rows: InputRows; path: string }) {
  const indices = createMemo(() =>
    Array.from({ length: Math.min(props.rows.count, MOST_INPUT_ROWS) }, (_, at) => at),
  );
  const columns = createMemo(() => INPUT_COLUMNS(props.rows));
  return (
    <div class={styles.inputs}>
      <Show when={props.rows.count > MOST_INPUT_ROWS}>
        <p class={panes.subtle}>
          {`The first ${MOST_INPUT_ROWS.toLocaleString()} of ${props.rows.count.toLocaleString()} inputs.`}
        </p>
      </Show>
      <Table
        label={`Inputs of ${props.path}`}
        rows={indices()}
        columns={columns()}
        exportName={`${props.path.replaceAll(/[^\w.-]+/gu, "_")}-inputs`}
      />
    </div>
  );
}
