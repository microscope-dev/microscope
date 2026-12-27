import { untrack } from "solid-js";

import ses from "../../node_modules/ses/dist/ses.umd.min.js?raw";
import { rgbOf } from "../charts/rgb";
import { utc } from "../time/zone";
import { assert } from "./assert";
import { closeImages } from "./visualization";

export interface RendererCode {
  name: string;
  source: string;
}

export interface RendererFailure {
  message: string;
  file: string | null;
  line: number | null;
  column: number | null;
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
  width: number;
  theme: "light" | "dark";
  palette: Palette;
  /** Whether to show times in UTC, instead of the zone the browser and its workers are in. */
  utc: boolean;
}

export type Outcome =
  | { kind: "visualization"; visualization: unknown }
  | { kind: "failed"; failure: RendererFailure }
  | { kind: "timeout" };

export function failureText(failure: RendererFailure): string {
  const column = failure.column === null ? "" : `:${failure.column}`;
  const line = failure.line === null ? "" : `:${failure.line}${column}`;
  const where = failure.file ? `${failure.file}${line}: ` : "";
  return `${where}${failure.message}`;
}

export const DRAW_TIMEOUT = 2_000;

export const READY_TIMEOUT = 5_000;

const PARALLEL = 4;

type FrameState =
  | { kind: "loading" }
  | { kind: "ready"; port: MessagePort }
  | { kind: "failed"; failure: RendererFailure }
  | { kind: "closed" };

const problem = (message: string): RendererFailure => ({
  message,
  file: null,
  line: null,
  column: null,
});

const NOT_STARTED = "the renderer frame did not start";
const LOST = "the renderer frame was lost";
const CLOSED = "the page closed the sandbox";

interface Pending {
  card: string;
  resolve: (outcome: Outcome) => void;
  timer: ReturnType<typeof setTimeout> | null;
}

type FrameMessage =
  | { type: "ready" }
  | { type: "loaded"; card: string; error: RendererFailure | null }
  | { type: "visualization"; card: string; id: number; visualization: unknown }
  | { type: "error"; card: string; id: number | null; error: RendererFailure };

/**
 * Runs renderers, which are untrusted code, in a hidden `sandbox="allow-scripts"` iframe: an
 * opaque origin with no way to the page's DOM, cookies, or storage. The page talks to it over a
 * MessageChannel it hands over once; the frame runs each draw in a worker of its own, ended once
 * the draw settles or runs past DRAW_TIMEOUT. At most PARALLEL draw at once, and the rest queue.
 *
 * A second load event means the frame navigated, so the sandbox is lost.
 */
export class Sandbox {
  private readonly frame: HTMLIFrameElement;
  private state: FrameState = { kind: "loading" };

  private readonly loaded: Promise<void>;
  private settle: () => void = () => {};
  private readonly readyTimer: ReturnType<typeof setTimeout>;
  private readonly pending = new Map<number, Pending>();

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

      this.frame.contentWindow?.postMessage({ type: "hello", ses }, "*", [channel.port2]);
    });
    this.frame.src = url;
    document.body.append(this.frame);
  }

  get spent(): boolean {
    return this.state.kind === "failed" || this.state.kind === "closed";
  }

  async draw(
    card: string,
    renderer: RendererCode,
    input: unknown,
    context: DrawContext,
    signal?: AbortSignal,
  ): Promise<Outcome> {
    if (signal?.aborted || !(await this.turn(signal))) {
      return { kind: "failed", failure: problem(CLOSED) };
    }
    assert(
      this.running >= 1 && this.running <= PARALLEL,
      `${this.running} draws run, not 1 to ${PARALLEL}`,
    );
    const state = await this.opened();
    if (state.kind !== "ready" || signal?.aborted) {
      this.leave();
      return { kind: "failed", failure: this.failure(state) };
    }
    const { port } = state;
    const id = this.next++;
    assert(!this.pending.has(id), `draw ${id} is already pending`);
    const cancel = () => this.release(card);
    signal?.addEventListener("abort", cancel);
    return new Promise<Outcome>((resolve) => {
      const pending: Pending = {
        card,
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
        port.postMessage({ type: "draw", card, id, renderer, input, context });
      } catch (error) {
        this.finish(id, { kind: "failed", failure: problem(String(error)) });
      }
    }).finally(() => signal?.removeEventListener("abort", cancel));
  }

  release(card: string): void {
    this.fail(card, problem("the drawing was cancelled"));
    // Posted at once when the frame is up, so a draw for the card that follows cannot reach the
    // frame first and lose its new worker to this release.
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
      this.finish(id, { kind: "failed", failure: problem(CLOSED) });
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
      this.finish(id, { kind: "failed", failure });
    }
  }

  private receive(message: Exclude<FrameMessage, { type: "ready" }>): void {
    switch (message.type) {
      case "visualization":
        if (this.pending.has(message.id)) {
          this.finish(message.id, { kind: "visualization", visualization: message.visualization });
        } else {
          // Its draw was cancelled or timed out; nothing will show its images.
          closeImages(message.visualization);
        }
        break;
      case "error":
        if (message.id === null) {
          this.fail(message.card, message.error);
        } else {
          this.finish(message.id, { kind: "failed", failure: message.error });
        }
        this.release(message.card);
        break;
      case "loaded":
        if (message.error !== null) {
          this.fail(message.card, message.error);
          this.release(message.card);
        }
        break;
    }
  }

  private fail(card: string, failure: RendererFailure): void {
    for (const [id, pending] of this.pending) {
      if (pending.card === card) {
        this.finish(id, { kind: "failed", failure });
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
): DrawContext {
  const theme = currentTheme();
  // Whoever draws decides when a change of zone draws again.
  return { previous, paths, width, theme, palette: palette(), utc: untrack(utc) };
}

export function currentTheme(): "light" | "dark" {
  const chosen = document.documentElement.dataset.mode;
  if (chosen === "light" || chosen === "dark") {
    return chosen;
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

/** A color as #rrggbb, which microscope.color.scale reads. */
const sixDigits = (color: string): string =>
  `#${rgbOf(color)
    .map((part) => part.toString(16).padStart(2, "0"))
    .join("")}`;

/**
 * The page's colors, named as renderers know them (see views/visualizers). Read fresh each
 * time, since a draw that follows a theme change must not see the old colors.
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
