import {
  createEffect,
  createMemo,
  createSignal,
  For,
  Match,
  onSettled,
  Show,
  Switch,
  untrack,
} from "solid-js";

import { isRecord } from "../../api";
import { themeVersion } from "../../charts/theme";
import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import { Button } from "../../ui/Button";
import { uniqueId } from "../../ui/focus";
import { useQuery } from "../../useQuery";
import { assert } from "../../visualize/assert";
import { type Card, cardsFor, type Offer, offersOf, partPath } from "../../visualize/cards";
import {
  DecodeError,
  type DrawReply,
  readDraw,
  readRenderer,
  type RendererInfo,
  type Value,
} from "../../visualize/decode";
import { buildPicture } from "../../visualize/draw";
import { closeImages, type Picture, PictureError, validate } from "../../visualize/picture";
import { type Pin, pinKey, pins } from "../../visualize/pins";
import {
  contextFor,
  DRAW_TIMEOUT,
  failureText,
  type Outcome,
  type RendererCode,
  Sandbox,
} from "../../visualize/sandbox";
import { type InputRows, inputRows } from "../../visualize/table";
import type { DebugSession } from "../session";
import { LiveDrawing, type LiveJob } from "./LiveDrawing";

import panes from "../panes.module.css";
import styles from "./Drawings.module.css";

const PINS = { draw: pins() };

/** Where cards draw from: the selected frame at one stop, with the views as they are now. */
interface At {
  frameId: number;
  epoch: number;
  views: number;
}

let shared: Sandbox | null = null;

/** The page's one sandbox, made again if its frame was lost. */
function sandbox(): Sandbox {
  if (shared?.spent) {
    shared.dispose();
    shared = null;
  }
  shared ??= new Sandbox("/visualizer-frame");
  return shared;
}

const message = (error: unknown) => (error instanceof Error ? error.message : String(error));

/**
 * What a card last drew, so a renderer can mark what changed since the stop before. Keyed by
 * path and renderer; a new session starts with none.
 */
class History {
  readonly #drawn = new Map<string, { epoch: number; inputs: Record<string, Value> }[]>();

  before(key: string, epoch: number): Record<string, Value> | null {
    const earlier = (this.#drawn.get(key) ?? []).filter((entry) => entry.epoch < epoch);
    return earlier.at(-1)?.inputs ?? null;
  }

  remember(key: string, epoch: number, inputs: Record<string, Value>): void {
    const entries = (this.#drawn.get(key) ?? []).filter((entry) => entry.epoch !== epoch);
    entries.push({ epoch, inputs });
    entries.sort((a, b) => a.epoch - b.epoch);
    this.#drawn.set(key, entries.slice(-4));
  }

  clear(): void {
    this.#drawn.clear();
  }
}

/**
 * Drawings of the values at the stop: every value whose views offer a renderer gets a card, and
 * pinned expressions (kept in the URL as `draw`) stay on screen from stop to stop.
 */
export function DrawingsPane(props: { session: DebugSession }) {
  const s = untrack(() => props.session);
  const [query, setQuery] = useQuery(PINS);
  const [offers, setOffers] = createSignal<readonly Offer[]>([]);
  const [views, setViews] = createSignal(0);
  const [renderers, setRenderers] = createSignal<readonly RendererInfo[]>([]);
  const history = new History();
  const sources = new Map<string, Promise<RendererCode>>();

  // Views edited on disk draw again; a new session forgets what the last one drew.
  createEffect(s.connection.transport, (transport) => {
    if (!transport) {
      return;
    }
    return transport.onEvent((event) => {
      if (event === "microscope/viewsChanged") {
        setViews((now) => now + 1);
      } else if (event === "microscope/sessionEnded") {
        history.clear();
        setOffers([]);
      }
    });
  });

  // A new stop bumps the epoch before its frames load, and asking about the last stop's frame
  // then fails. That failure would clear every card and restart live renderers, losing their
  // camera, so wait for a frame first seen at the latest stop.
  const seenAt = new WeakMap<object, number>();
  const at = createMemo((): At | null => {
    const frame = s.frame();
    const stop = s.stops()[0]?.seq ?? 0;
    if (frame && !seenAt.has(frame)) {
      seenAt.set(frame, stop);
    }
    return s.status() === "stopped" && frame && seenAt.get(frame) === stop
      ? { frameId: frame.id, epoch: s.epoch(), views: views() }
      : null;
  });

  // The values with drawings in the selected frame. While the program runs the last ones stay,
  // so cards keep their place and their drawing until the next stop.
  createEffect(
    () => [at(), s.status()] as const,
    ([now, status]) => {
      if (status === "idle" || status === "ended" || status === "loaded") {
        setOffers([]);
        return;
      }
      if (now === null) {
        return;
      }
      let gone = false;
      const load = async () => {
        const reply = await s.request("scopes", { frameId: now.frameId });
        const scopes =
          isRecord(reply.body) && Array.isArray(reply.body.scopes) ? reply.body.scopes : [];
        const references = scopes.flatMap((scope) =>
          isRecord(scope) &&
          scope.expensive !== true &&
          typeof scope.variablesReference === "number" &&
          scope.variablesReference !== 0
            ? [scope.variablesReference]
            : [],
        );
        const replies = await Promise.all(
          references.map((variablesReference) => s.request("variables", { variablesReference })),
        );
        const found = replies.flatMap((variables) => offersOf(variables.body));
        if (!gone) {
          setOffers(found);
        }
      };
      load().catch(() => {
        if (!gone) {
          setOffers([]);
        }
      });
      return () => {
        gone = true;
      };
    },
  );

  // Every renderer the session knows, for drawing any expression with one.
  createEffect(
    () => [s.status(), views()] as const,
    ([status]) => {
      if (status === "idle" || status === "ended") {
        setRenderers([]);
        return;
      }
      let gone = false;
      s.request("microscope/renderers")
        .then((reply) => {
          const list =
            isRecord(reply.body) && Array.isArray(reply.body.renderers) ? reply.body.renderers : [];
          return gone || setRenderers(list.map((each) => readRenderer(each)));
        })
        .catch(() => gone || setRenderers([]));
      return () => {
        gone = true;
      };
    },
  );

  const cards = createMemo(() => cardsFor(offers(), query().draw));

  // A card pinned here scrolls into view when it mounts, or it may sit unseen below the fold.
  let reveal: string | null = null;

  const pin = (next: Pin) => {
    reveal = pinKey(next);
    const now = query().draw;
    if (!now.some((each) => pinKey(each) === pinKey(next))) {
      setQuery({ draw: [...now, next] });
    }
  };
  const unpin = (gone: Pin) =>
    setQuery({ draw: query().draw.filter((each) => pinKey(each) !== pinKey(gone)) });
  const repin = (old: Pin, renderer: string) =>
    setQuery(
      {
        draw: query().draw.map((each) =>
          pinKey(each) === pinKey(old) ? { path: old.path, renderer } : each,
        ),
      },
      { replace: true },
    );

  const source = (renderer: RendererInfo): Promise<RendererCode> => {
    let found = sources.get(renderer.digest);
    if (!found) {
      found = (async () => {
        const reply = await s.request("microscope/renderer", { digest: renderer.digest });
        if (!isRecord(reply.body) || typeof reply.body.source !== "string") {
          throw new Error(`the server sent no source for ${renderer.name}`);
        }
        return { name: renderer.name, digest: renderer.digest, source: reply.body.source };
      })();
      // A failed load is tried again on the next draw.
      found.catch(() => sources.delete(renderer.digest));
      sources.set(renderer.digest, found);
    }
    return found;
  };

  const context: CardContext = {
    revealed: (key) => {
      const now = reveal === key;
      if (now) {
        reveal = null;
      }
      return now;
    },
    session: s,
    at,
    history,
    source,
    pin,
    unpin,
    repin,
  };

  return (
    <div class={panes.pane}>
      <DrawForm renderers={renderers()} onDraw={pin} />
      <div class={[panes.scroll, styles.cards]}>
        <Show
          when={cards().length > 0}
          fallback={
            <p class={panes.empty}>
              {s.status() === "stopped"
                ? "No value here has a drawing. Draw an expression above, or give its type a visualize in a .views file."
                : "Drawings show when the program stops."}
            </p>
          }
        >
          <For each={cards()} keyed={(card) => card.key}>
            {(card) => <DrawingCard card={card()} context={context} />}
          </For>
        </Show>
      </div>
    </div>
  );
}

/** Draw any expression with any renderer, as a pin. */
function DrawForm(props: { renderers: readonly RendererInfo[]; onDraw: (pin: Pin) => void }) {
  const [expression, setExpression] = createSignal("");
  const [renderer, setRenderer] = createSignal("");
  const chosen = () => renderer() || props.renderers[0]?.name || "";
  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    const path = expression().trim();
    if (path !== "" && chosen() !== "") {
      props.onDraw({ path, renderer: chosen() });
      setExpression("");
    }
  };
  return (
    <form class={panes.toolbar} onSubmit={submit}>
      <input
        class={[panes.input, panes.grow, panes.mono]}
        aria-label="Expression to draw"
        placeholder="Expression to draw"
        value={expression()}
        onInput={(event) => setExpression(event.currentTarget.value)}
      />
      <select
        class={panes.input}
        aria-label="Renderer"
        value={chosen()}
        onChange={(event) => setRenderer(event.currentTarget.value)}
      >
        <For each={props.renderers}>{(each) => <option value={each.name}>{each.name}</option>}</For>
      </select>
      <Button type="submit" disabled={expression().trim() === "" || chosen() === ""}>
        Draw
      </Button>
    </form>
  );
}

interface CardContext {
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

type Shown =
  | { epoch: number; picture: Picture; renderer: RendererInfo; inputs: Inputs }
  | { epoch: number; live: LiveJob; renderer: RendererInfo; inputs: Inputs }
  | { epoch: number; problem: string; inputs: Inputs | null };

type Inputs = Record<string, Value>;

interface Job {
  epoch: number;
  key: string;
  source: RendererCode;
  renderer: RendererInfo;
  inputs: Inputs;
  paths: Record<string, string | null>;
}

/** A card draws again when its width changes by this many pixels. */
const RESIZED = 8;

function outcomeProblem(outcome: Outcome): string | null {
  switch (outcome.kind) {
    case "timeout":
      return `The renderer took longer than ${DRAW_TIMEOUT / 1_000} s, so microscope stopped it.`;
    case "failed":
      return failureText(outcome.failure);
    case "picture":
    case "live":
      return null;
  }
}

function originLabel(origin: string): string {
  return origin === "built-in" ? "built-in" : (origin.split("/").at(-1) ?? origin);
}

function DrawingCard(props: { card: Card; context: CardContext }) {
  const context = untrack(() => props.context);
  const s = context.session;
  const id = uniqueId("drawing");
  let holder: HTMLElement | undefined;
  let body: HTMLDivElement | undefined;
  const [visible, setVisible] = createSignal(false);
  const [tab, setTab] = createSignal<string | null>(null);
  const [selected, setSelected] = createSignal<{
    path: string;
    frameId: number;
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
    assert(outcome.kind === "picture", `draw outcome ${outcome.kind} unhandled`);
    try {
      const picture = validate(outcome.picture);
      context.history.remember(job.key, epoch, inputs);
      return { epoch, picture, renderer: job.renderer, inputs };
    } catch (error) {
      closeImages(outcome.picture);
      return {
        epoch,
        problem:
          error instanceof PictureError
            ? `${job.renderer.name}.js returned a picture the page cannot show: ${error.message}`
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
              error instanceof DecodeError ? `Cannot draw: ${error.message}` : message(error),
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
            fail(now.epoch, `Cannot load renderer ${reply.renderer.name}: ${message(error)}`);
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
    if (context.revealed(untrack(() => props.card.key))) {
      element.scrollIntoView({ block: "nearest" });
    }
    return () => {
      observer.disconnect();
      shared?.release(id);
    };
  });

  const picture = createMemo(() => {
    const current = shown();
    return current && "picture" in current ? current.picture : null;
  });

  createEffect(picture, (now) => {
    const element = body;
    assert(element !== undefined, "a drawing card mounted without its body");
    element.replaceChildren();
    if (now) {
      element.append(buildPicture(now, (path) => select(path)));
    }
  });

  const select = (part: string) => {
    const now = context.at();
    if (now !== null) {
      setSelected({
        path: partPath(props.card.path, part),
        frameId: now.frameId,
        epoch: now.epoch,
      });
    }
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
        hidden={!picture()}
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
      <Show when={picture()?.caption}>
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
          <SelectedPart
            session={s}
            path={chosen().path}
            frameId={chosen().frameId}
            onClose={() => setSelected(null)}
          />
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

/** The part of a value a renderer selected, read at the stop it was drawn at. */
function SelectedPart(props: {
  session: DebugSession;
  path: string;
  frameId: number;
  onClose: () => void;
}) {
  const [value, setValue] = createSignal<{ text: string; error: boolean } | null>(null);
  createEffect(
    () => [props.path, props.frameId] as const,
    ([path, frameId]) => {
      setValue(null);
      let gone = false;
      const load = async () => {
        try {
          const reply = await props.session.request("evaluate", {
            expression: path,
            frameId,
            context: "watch",
          });
          const result =
            isRecord(reply.body) && typeof reply.body.result === "string" ? reply.body.result : "";
          if (!gone) {
            setValue({ text: result, error: false });
          }
        } catch (error) {
          if (!gone) {
            setValue({ text: message(error), error: true });
          }
        }
      };
      load().catch(() => {});
      return () => {
        gone = true;
      };
    },
  );
  return (
    <div class={styles.selected} role="region" aria-label={`Part ${props.path}`}>
      <span class={[panes.mono, styles.path]}>{props.path}</span>
      <Switch fallback={<span class={panes.subtle}>Reading…</span>}>
        <Match when={value()}>
          {(read) => (
            <output class={[panes.mono, read().error && panes.error]}>{read().text}</output>
          )}
        </Match>
      </Switch>
      <Button variant="ghost" aria-label="Close part" onClick={() => props.onClose()}>
        Close
      </Button>
    </div>
  );
}

/**
 * Keeps at most one sandbox draw in flight per card and draws only the latest job, at most once
 * a frame. A result from an older stop than the one shown is dropped, and pictures no longer
 * shown free their images.
 */
function useDrawQueue(options: {
  id: string;
  holder: () => HTMLElement | null;
  body: () => HTMLElement | null;
  shownFor: (job: Job, outcome: Outcome) => Shown;
  history: History;
}): {
  shown: () => Shown | null;
  busy: () => boolean;
  draw(job: Job): void;
  fail(epoch: number, problem: string): void;
} {
  const [shown, setShown] = createSignal<Shown | null>(null);
  const [drawing, setDrawing] = createSignal(false);

  let current: Shown | null = null;
  let wanted: Job | null = null;
  let busy = false;
  let frame: number | null = null;
  let mounted = true;
  let started: Job | null = null;
  let startedWidth = 0;
  // Counts what the card asked for. A result shows only if nothing was asked since its draw
  // was, so a slow draw for one renderer tab cannot cover what a newer one shows.
  let generation = 0;
  let wantedGeneration = 0;

  const show = (next: Shown, asked: number) => {
    if (mounted && asked === generation) {
      free(current);
      current = next;
      setShown(next);
    } else {
      free(next);
    }
  };

  const pump = () => {
    if (busy || frame !== null || wanted === null) {
      return;
    }
    frame = requestAnimationFrame(() => {
      frame = null;
      const job = wanted;
      const asked = wantedGeneration;
      wanted = null;
      if (job === null || !mounted) {
        setDrawing(false);
        return;
      }
      assert(!busy, `card ${options.id} starts a draw with one running`);
      busy = true;
      setDrawing(true);
      started = job;
      startedWidth = offeredWidth(options.holder(), options.body());
      const context = contextFor(
        options.history.before(job.key, job.epoch),
        job.paths,
        startedWidth,
      );
      const finish = async () => {
        const outcome = await sandbox().draw(options.id, job.source, job.inputs, context);
        assert(busy, `card ${options.id} finished a draw it did not start`);
        busy = false;
        show(options.shownFor(job, outcome), asked);
        pump();
        if (!busy && frame === null) {
          setDrawing(false);
        }
      };
      finish().catch(() => {});
    });
  };

  const draw = (job: Job) => {
    generation += 1;
    wanted = job;
    wantedGeneration = generation;
    pump();
  };

  const fail = (epoch: number, problem: string) => {
    generation += 1;
    wanted = null;
    started = null;
    show({ epoch, problem, inputs: null }, generation);
  };

  onSettled(() => {
    mounted = true;
    const element = options.holder();
    assert(element !== null, "a draw queue mounted without its card");
    const observer = new ResizeObserver(() => {
      const job = started;
      const width = offeredWidth(options.holder(), options.body());
      if (job !== null && wanted === null && Math.abs(width - startedWidth) >= RESIZED) {
        // Redraws what was asked for last, so it counts as that ask.
        wanted = job;
        wantedGeneration = generation;
        pump();
      }
    });
    observer.observe(element);
    return () => {
      observer.disconnect();
      mounted = false;
      if (frame !== null) {
        cancelAnimationFrame(frame);
        frame = null;
      }
      free(current);
      current = null;
    };
  });

  return { shown, busy: drawing, draw, fail };
}

function free(shown: Shown | null): void {
  if (shown !== null && "picture" in shown) {
    closeImages(shown.picture);
  }
}

function offeredWidth(card: HTMLElement | null, body: HTMLElement | null): number {
  if (card === null || body === null) {
    return 600;
  }
  const style = getComputedStyle(body);
  // oxlint-disable-next-line unicorn/prefer-number-coercion -- the padding ends in px, which Number rejects
  const padding = Number.parseFloat(style.paddingLeft) + Number.parseFloat(style.paddingRight);
  return Math.floor(card.clientWidth - padding) || 600;
}
