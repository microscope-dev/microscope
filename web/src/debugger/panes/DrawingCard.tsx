import { createEffect, createMemo, createSignal, For, onSettled, Show, untrack } from "solid-js";

import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import { Button } from "../../ui/Button";
import { uniqueId } from "../../ui/focus";
import { assert } from "../../visualize/assert";
import { type Card, partPath } from "../../visualize/cards";
import { DecodeError, type DrawReply, readDraw, type RendererInfo } from "../../visualize/decode";
import { buildVisualization } from "../../visualize/draw";
import type { Pin } from "../../visualize/pins";
import type { Control } from "../../visualize/protocol";
import type { Outcome, VisualModule } from "../../visualize/sandbox";
import { type createSharedVisualState, enrichTooltips } from "../../visualize/shared";
import { type InputRows, inputRows } from "../../visualize/table";
import { themeVersion } from "../../visualize/theme";
import type { DebugSession } from "../session";
import {
  type At,
  errorMessage,
  type History,
  type Job,
  originLabel,
  outcomeProblem,
  releaseSandbox,
  selectedInput,
  type Shown,
  useDrawQueue,
} from "./drawController";
import { keepInView } from "./keepInView";

import panes from "../panes.module.css";
import styles from "./Drawings.module.css";

export interface CardContext {
  /** Whether the card with this key was just pinned, once. */
  revealed: (key: string) => boolean;
  session: DebugSession;
  at: () => At | null;
  history: History;
  source: (renderer: RendererInfo) => Promise<VisualModule>;
  pin: (pin: Pin) => void;
  unpin: (pin: Pin) => void;
  repin: (pin: Pin, renderer: string) => void;
  shared: ReturnType<typeof createSharedVisualState>;
  reportControls: (key: string, controls: readonly Control[]) => void;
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
      const controls = outcome.kind === "failed" ? outcome.controls : [];
      context.reportControls(
        untrack(() => props.card.key),
        controls,
      );
      return { epoch, problem: failed, inputs, controls };
    }
    assert(outcome.kind === "visualization", `draw outcome ${outcome.kind} unhandled`);
    const visualization = enrichTooltips(outcome.visualization, inputs, job.paths);
    context.history.remember(job.key, epoch, inputs, job.rawInputs);
    context.reportControls(
      untrack(() => props.card.key),
      outcome.controls,
    );
    return {
      epoch,
      visualization,
      renderer: job.renderer,
      inputs,
      paths: job.paths,
      pathOffsets: job.pathOffsets,
      controls: outcome.controls,
    };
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
      ? {
          now,
          name,
          path: props.card.path,
          theme: themeVersion(),
          controls: context.shared.controls(),
          selected: context.shared.selected(),
        }
      : null;
  });
  let asked: ReturnType<typeof ask> = null;

  // Asks the server for the inputs, then the sandbox for the drawing, whenever the stop, the
  // renderer, the views, the theme, or shared controls/selection change while the card is on screen.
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
      const { now, name, path, controls, selected: selectedPath } = wanted;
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
        let code: VisualModule;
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
            rawInputs: reply.rawInputs,
            paths: reply.paths,
            pathOffsets: reply.pathOffsets,
            state: { controls, selected: selectedPath },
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
    const key = untrack(() => props.card.key);
    assert(element !== undefined, "a drawing card mounted without its element");
    const observer = new IntersectionObserver((entries) => {
      setVisible(entries.some((entry) => entry.isIntersecting));
    });
    observer.observe(element);
    const release = context.revealed(key) ? keepInView(element) : null;
    return () => {
      release?.();
      observer.disconnect();
      context.reportControls(key, []);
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
      element.append(
        buildVisualization(
          now,
          (path) => select(path),
          undefined,
          (path) => context.shared.setHovered(path),
        ),
      );
    }
  });

  // Light up marks whose `data-shows` matches the hovered or selected path across sibling cards.
  createEffect(
    () => [visualization(), context.shared.hovered(), context.shared.selected()] as const,
    ([, hovered, selectedPath]) => {
      const element = body;
      if (!element) return;
      for (const node of element.querySelectorAll<SVGElement | HTMLElement>("[data-shows]")) {
        const shows = node.dataset.shows;
        const lit = shows !== undefined && (shows === hovered || shows === selectedPath);
        if (lit) node.dataset.lit = "true";
        else delete node.dataset.lit;
      }
    },
  );

  const select = (part: string) => {
    const current = shown();
    if (!current || "problem" in current || current.epoch !== context.at()?.epoch) return;
    context.shared.toggleSelect(part);
    const text = selectedInput(current.inputs, current.paths, part, current.pathOffsets);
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
