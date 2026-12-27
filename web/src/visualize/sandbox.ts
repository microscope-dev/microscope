import { untrack } from "solid-js";

import { rgbOf } from "../charts/rgb";
import { utc } from "../time/zone";
import { assert } from "./assert";
import { type Control, decodeAnswer, encodeValue } from "./protocol";
import type { Visualization } from "./visualization";
import { VisualizationError } from "./visualization";

export interface VisualModule {
  name: string;
  digest: string;
  wasm: Uint8Array;
}

export interface RendererFailure {
  message: string;
}

export interface Palette {
  ink: string;
  ink2: string;
  ink3: string;
  paper: string;
  surface: string;
  line: string;
  accent: string;
  changed: string;
  good: string;
  bad: string;
  series: string[];
  /** From few to many, for heatmaps. */
  heat: string[];
}

export interface DrawContext {
  previous: unknown;
  paths: Record<string, string | null>;
  pathOffsets?: Record<string, number>;
  width: number;
  height?: number;
  theme: "light" | "dark";
  palette: Palette;
  /** Whether to show times in UTC, instead of the zone the browser is in. */
  utc: boolean;
  /** Precomputed local time-zone transitions for Wasm guests. */
  zones?: readonly (readonly [bigint, bigint, string])[];
}

export interface DrawState {
  controls: Record<string, number | boolean | string>;
  selected: string | null;
}

export interface DrawOptions {
  signal?: AbortSignal;
  state?: DrawState;
  rowCount?: number;
}

export type Outcome =
  | { kind: "visualization"; visualization: Visualization; controls: Control[] }
  | { kind: "failed"; failure: RendererFailure; controls: Control[] }
  | { kind: "timeout" };

export function failureText(failure: RendererFailure): string {
  return failure.message;
}

export const DRAW_TIMEOUT = 2_000;

export const READY_TIMEOUT = 5_000;

const PARALLEL = 4;

type FrameState =
  | { kind: "loading" }
  | { kind: "ready"; port: MessagePort }
  | { kind: "failed"; failure: RendererFailure }
  | { kind: "closed" };

const problem = (message: string): RendererFailure => ({ message });

const NOT_STARTED = "the visualizer frame did not start";
const LOST = "the visualizer frame was lost";
const CLOSED = "the page closed the sandbox";

interface Pending {
  card: string;
  rowCount: number | undefined;
  resolve: (outcome: Outcome) => void;
  timer: ReturnType<typeof setTimeout> | null;
}

type FrameMessage =
  | { type: "ready" }
  | { type: "drawn"; card: string; id: number; bytes: Uint8Array }
  | { type: "error"; card: string; id: number | null; message: string };

/**
 * Runs Wasm visualizers in a hidden `sandbox="allow-scripts"` iframe: an opaque
 * origin with `'wasm-unsafe-eval'`, no network, cookies, or storage. The frame
 * keeps a small warm worker pool so repeated draws reuse compiled modules while
 * running every draw in a fresh `WebAssembly.Instance`, and terminates any
 * worker that traps, errors, cancels, or runs past `DRAW_TIMEOUT`.
 */
export class Sandbox {
  private readonly frame: HTMLIFrameElement;
  private state: FrameState = { kind: "loading" };

  private readonly loaded: Promise<void>;
  private settle: () => void = () => {};
  private readonly readyTimer: ReturnType<typeof setTimeout>;
  private readonly pending = new Map<number, Pending>();
  private readonly sentDigests = new Set<string>();

  private readonly waiting: ((go: boolean) => void)[] = [];
  private running = 0;
  private next = 1;

  constructor(url: string) {
    this.frame = document.createElement("iframe");
    this.frame.setAttribute("sandbox", "allow-scripts");
    this.frame.hidden = true;
    this.frame.title = "renderers";
    this.loaded = new Promise((resolve) => {
      this.settle = resolve;
    });

    this.readyTimer = setTimeout(() => this.lose(NOT_STARTED), READY_TIMEOUT);
    let greeted = false;
    this.frame.addEventListener("load", () => {
      if (greeted) {
        this.lose(LOST);
        return;
      }
      greeted = true;
      const channel = new MessageChannel();
      channel.port1.addEventListener("message", (event) => {
        const message = event.data as FrameMessage;
        if (message.type !== "ready") {
          this.receive(message);
        } else if (this.state.kind === "loading") {
          clearTimeout(this.readyTimer);
          this.state = { kind: "ready", port: channel.port1 };
          this.settle();
        }
      });
      channel.port1.start();

      this.frame.contentWindow?.postMessage({ type: "hello" }, "*", [channel.port2]);
    });
    this.frame.src = url;
    document.body.append(this.frame);
  }

  get spent(): boolean {
    return this.state.kind === "failed" || this.state.kind === "closed";
  }

  async draw(
    card: string,
    module: VisualModule,
    input: unknown,
    context: DrawContext,
    options?: DrawOptions | AbortSignal,
  ): Promise<Outcome> {
    const resolved: DrawOptions =
      options instanceof AbortSignal ? { signal: options } : (options ?? {});
    const { signal, state: drawState, rowCount } = resolved;
    if (signal?.aborted || !(await this.turn(signal))) {
      return { kind: "failed", failure: problem(CLOSED), controls: [] };
    }
    assert(
      this.running >= 1 && this.running <= PARALLEL,
      `${this.running} draws run, not 1 to ${PARALLEL}`,
    );
    const frameState = await this.opened();
    if (frameState.kind !== "ready" || signal?.aborted) {
      this.leave();
      return { kind: "failed", failure: this.failure(frameState), controls: [] };
    }
    let encoded: Uint8Array;
    try {
      encoded = encodeValue({
        input,
        context: {
          previous: context.previous,
          paths: context.paths,
          ...(context.pathOffsets && { path_offsets: context.pathOffsets }),
          width: context.width,
          ...(context.height !== undefined && { height: context.height }),
          theme: context.theme,
          palette: context.palette,
          zones: context.zones ?? [],
        },
        state: drawState ?? { controls: {}, selected: null },
      });
    } catch (error) {
      this.leave();
      return {
        kind: "failed",
        failure: problem(error instanceof Error ? error.message : String(error)),
        controls: [],
      };
    }

    const { port } = frameState;
    const id = this.next++;
    assert(!this.pending.has(id), `draw ${id} is already pending`);
    const cancel = () => this.release(card);
    signal?.addEventListener("abort", cancel);
    const firstSend = !this.sentDigests.has(module.digest);
    if (firstSend) {
      this.sentDigests.add(module.digest);
    }
    return new Promise<Outcome>((resolve) => {
      const pending: Pending = {
        card,
        rowCount,
        resolve,
        timer: setTimeout(() => {
          if (!this.frame.isConnected) {
            this.lose(LOST);
            return;
          }
          this.finish(id, { kind: "timeout" });
          this.release(card);
        }, DRAW_TIMEOUT),
      };
      this.pending.set(id, pending);
      try {
        port.postMessage(
          {
            type: "draw",
            card,
            id,
            name: module.name,
            digest: module.digest,
            wasm: firstSend ? module.wasm : null,
            input: encoded,
          },
          [encoded.buffer],
        );
      } catch (error) {
        this.finish(id, {
          kind: "failed",
          failure: problem(error instanceof Error ? error.message : String(error)),
          controls: [],
        });
      }
    }).finally(() => signal?.removeEventListener("abort", cancel));
  }

  release(card: string): void {
    this.fail(card, problem("the drawing was cancelled"));
    if (this.state.kind === "ready") {
      const { port } = this.state;
      port.postMessage({ type: "release", card });
      return;
    }
    void (async () => {
      const state = await this.opened();
      if (state.kind === "ready") {
        const { port } = state;
        port.postMessage({ type: "release", card });
      }
    })();
  }

  dispose(): void {
    clearTimeout(this.readyTimer);
    if (this.state.kind === "ready") {
      this.state.port.close();
    }
    this.state = { kind: "closed" };
    this.settle();
    for (const waiting of this.waiting.splice(0)) {
      waiting(false);
    }
    for (const id of this.pending.keys()) {
      this.finish(id, { kind: "failed", failure: problem(CLOSED), controls: [] });
    }
    assert(this.pending.size === 0, `${this.pending.size} draws outlive the sandbox`);
    this.frame.remove();
  }

  private async opened(): Promise<FrameState> {
    await this.loaded;
    if (this.state.kind === "ready" && !this.frame.isConnected) {
      this.lose(LOST);
    }
    return this.state;
  }

  private failure(state: FrameState): RendererFailure {
    return state.kind === "failed" ? state.failure : problem(CLOSED);
  }

  private lose(message: string): void {
    if (this.state.kind === "failed" || this.state.kind === "closed") {
      return;
    }
    clearTimeout(this.readyTimer);
    if (this.state.kind === "ready") {
      this.state.port.close();
    }
    const failure = problem(message);
    this.state = { kind: "failed", failure };
    this.settle();
    this.frame.remove();
    for (const id of this.pending.keys()) {
      this.finish(id, { kind: "failed", failure, controls: [] });
    }
  }

  private receive(message: Exclude<FrameMessage, { type: "ready" }>): void {
    switch (message.type) {
      case "drawn": {
        const pending = this.pending.get(message.id);
        if (pending === undefined) {
          return;
        }
        try {
          const answer = decodeAnswer(message.bytes, pending.rowCount);
          if (answer.kind === "error") {
            this.finish(message.id, {
              kind: "failed",
              failure: problem(answer.message),
              controls: answer.controls,
            });
          } else {
            this.finish(message.id, {
              kind: "visualization",
              visualization: answer.visualization,
              controls: answer.controls,
            });
          }
        } catch (error) {
          const text =
            error instanceof VisualizationError
              ? `returned a visualization the page cannot show: ${error.message}`
              : error instanceof Error
                ? error.message
                : String(error);
          this.finish(message.id, {
            kind: "failed",
            failure: problem(text),
            controls: [],
          });
        }
        break;
      }
      case "error":
        if (message.id === null) {
          this.fail(message.card, problem(message.message));
        } else {
          this.finish(message.id, {
            kind: "failed",
            failure: problem(message.message),
            controls: [],
          });
        }
        break;
    }
  }

  private fail(card: string, failure: RendererFailure): void {
    for (const [id, pending] of this.pending) {
      if (pending.card === card) {
        this.finish(id, { kind: "failed", failure, controls: [] });
      }
    }
  }

  private finish(id: number, outcome: Outcome): void {
    const pending = this.pending.get(id);
    if (pending === undefined) {
      return;
    }
    this.pending.delete(id);
    assert(pending.timer !== null, `draw ${id} has no timer`);
    clearTimeout(pending.timer);
    this.leave();
    pending.resolve(outcome);
  }

  private leave(): void {
    this.running -= 1;
    assert(this.running >= 0, `${this.running} draws run`);
    this.waiting.shift()?.(true);
  }

  private turn(signal?: AbortSignal): Promise<boolean> {
    if (this.state.kind === "closed") {
      return Promise.resolve(false);
    }
    if (this.running < PARALLEL) {
      this.running += 1;
      return Promise.resolve(true);
    }
    return new Promise((resolve) => {
      const cancel = () => {
        this.waiting.splice(this.waiting.indexOf(start), 1);
        resolve(false);
      };
      const start = (go: boolean) => {
        signal?.removeEventListener("abort", cancel);
        if (go) {
          this.running += 1;
        }
        resolve(go);
      };
      signal?.addEventListener("abort", cancel, { once: true });
      this.waiting.push(start);
    });
  }
}

export function contextFor(
  previous: unknown,
  paths: Record<string, string | null>,
  width: number,
  extra?: Pick<DrawContext, "height" | "pathOffsets" | "zones">,
): DrawContext {
  const theme = currentTheme();
  return {
    previous,
    paths,
    width,
    theme,
    palette: palette(),
    utc: untrack(utc),
    ...extra,
  };
}

export function currentTheme(): "light" | "dark" {
  const chosen = document.documentElement.dataset.mode;
  if (chosen === "light" || chosen === "dark") {
    return chosen;
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

/** A color as #rrggbb, which visualizers parse. */
const sixDigits = (color: string): string =>
  `#${rgbOf(color)
    .map((part) => part.toString(16).padStart(2, "0"))
    .join("")}`;

/**
 * The page's colors, named as visualizers know them. Read fresh each time, since
 * a draw that follows a theme change must not see the old colors.
 */
export function palette(): Palette {
  const probe = document.createElement("span");
  probe.style.display = "none";
  document.body.append(probe);
  const read = (token: string) => {
    probe.style.color = `var(${token})`;
    return sixDigits(getComputedStyle(probe).color);
  };
  const found: Palette = {
    ink: read("--ink-primary"),
    ink2: read("--ink-muted"),
    ink3: read("--ink-subtle"),
    paper: read("--bg-canvas"),
    surface: read("--bg-surface"),
    line: read("--border-subtle"),
    accent: read("--accent"),
    changed: read("--status-warn"),
    good: read("--status-ok"),
    bad: read("--status-err"),
    series: Array.from({ length: 8 }, (_, at) => read(`--chart-series-${at + 1}`)),
    heat: Array.from({ length: 7 }, (_, at) => read(`--chart-heat-${at}`)),
  };
  probe.remove();
  return found;
}
