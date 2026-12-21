import ses from "../../node_modules/ses/dist/ses.umd.min.js?raw";
import { assert } from "./assert";
import { closeImages } from "./visualization";

export interface RendererCode {
  name: string;
  digest: string;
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
}

export interface DrawContext {
  previous: unknown;

  paths: Record<string, string | null>;
  width: number;
  theme: "light" | "dark";
  palette: Palette;
}

export interface LiveContext extends DrawContext {
  height: number;
}

export type Outcome =
  | { kind: "visualization"; visualization: unknown }
  | { kind: "live" }
  | { kind: "failed"; failure: RendererFailure }
  | { kind: "timeout" };

export interface LivePointer {
  type: "down" | "move" | "up" | "wheel" | "leave";
  x: number;
  y: number;
  dx: number;
  dy: number;
  buttons: number;
  wheel: number;
  shift: boolean;
  ctrl: boolean;
  alt: boolean;
}

interface LiveKey {
  key: string;
  shift: boolean;
  ctrl: boolean;
  alt: boolean;
}

export type LiveFailure =
  | { kind: "failed"; failure: RendererFailure }
  | { kind: "unresponsive" }
  | { kind: "lost" };

export function failureText(failure: RendererFailure): string {
  const column = failure.column === null ? "" : `:${failure.column}`;
  const line = failure.line === null ? "" : `:${failure.line}${column}`;
  const where = failure.file ? `${failure.file}${line}: ` : "";
  return `${where}${failure.message}`;
}

export interface LiveListener {
  waiting(): void;

  started(): void;

  frame(bitmap: ImageBitmap | null): void;
  redraw(): void;
  animate(on: boolean): void;
  caption(text: string): void;
  hint(text: string | null): void;
  select(path: string): void;

  failed(failure: LiveFailure): void;
}

export interface LiveSession {
  frame(time: number): void;
  update(input: unknown, context: LiveContext): void;

  resize(width: number, height: number): void;
  pointer(event: LivePointer): void;
  key(event: LiveKey): void;

  stop(): void;
}

export const DRAW_TIMEOUT = 2_000;

export const READY_TIMEOUT = 5_000;

const PARALLEL = 4;

const LIVE_PARALLEL = 4;

const PING_EVERY = 1_000;

export const UNRESPONSIVE = 2_000;

const MOST_EARLY = 256;

const WATCH_EVERY = 100;

const MOST_TOLD = 1_000;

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
  digest: string;
  resolve: (outcome: Outcome) => void;
  timer: ReturnType<typeof setTimeout> | null;
}

type FrameMessage =
  | { type: "ready" }
  | { type: "loaded"; card: string; error: RendererFailure | null }
  | { type: "visualization"; card: string; id: number; visualization: unknown }
  | { type: "live"; card: string; id: number }
  | { type: "error"; card: string; id: number | null; error: RendererFailure }
  | { type: "frame"; card: string; bitmap: ImageBitmap | null }
  | { type: "redraw"; card: string }
  | { type: "animate"; card: string; on: boolean }
  | { type: "caption"; card: string; text: string }
  | { type: "hint"; card: string; text: string | null }
  | { type: "select"; card: string; path: string }
  | { type: "lost"; card: string }
  | { type: "pong"; card: string };

interface Live {
  listener: LiveListener;
  pong(): void;

  told(): void;
  end(failure: LiveFailure): void;
}

/**
 * Runs renderers, which are untrusted code, in a hidden `sandbox="allow-scripts"` iframe: an
 * opaque origin with no way to the page's DOM, cookies, or storage. The page talks to it over a
 * MessageChannel it hands over once; the frame runs each draw in a worker of its own, ended once
 * the draw settles or runs past DRAW_TIMEOUT, and each live drawing in one it keeps.
 *
 * A second load event means the frame navigated, so the sandbox is lost. Visualizations and live
 * drawings queue separately, at most PARALLEL and LIVE_PARALLEL at once, and a live drawing that
 * stops answering pings or floods the page with messages is ended.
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

  // Cache digests that returned `{ type: "live" }` so subsequent `draw()` calls short-circuit without round-tripping.
  private readonly liveDigests = new Set<string>();

  private readonly lives = new Map<string, Live>();

  private readonly liveWaiting: ((go: boolean) => void)[] = [];
  private liveRunning = 0;
  private nextLive = 1;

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
    if (this.liveDigests.has(renderer.digest)) {
      return { kind: "live" };
    }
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
        digest: renderer.digest,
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

  live(
    card: string,
    renderer: RendererCode,
    input: unknown,
    context: LiveContext,
    size: { width: number; height: number },
    listener: LiveListener,
  ): LiveSession {
    const key = `${card}~live${this.nextLive++}`;
    let current = { input, context, size };
    let port: MessagePort | null = null;
    let ended = false;
    let asked: number | null = null;
    let pinged = 0;
    let told = 0;
    let watchdog: ReturnType<typeof setInterval> | null = null;

    const early: Record<string, unknown>[] = [];
    const send = (message: Record<string, unknown>, transfer: Transferable[] = []) => {
      port?.postMessage({ ...message, card: key }, transfer);
    };
    const given = (message: Record<string, unknown>) => {
      if (port !== null) {
        send(message);
      } else if (!ended && early.length < MOST_EARLY) {
        early.push(message);
      }
    };
    const finish = () => {
      if (ended) {
        return false;
      }
      ended = true;
      if (watchdog !== null) {
        clearInterval(watchdog);
      }
      if (port !== null) {
        assert(this.lives.get(key) === live, `live session ${key} is not in lives`);
        this.lives.delete(key);
        send({ type: "release" });
        this.liveRunning -= 1;
        assert(this.liveRunning >= 0, `${this.liveRunning} live sessions run`);
        this.liveWaiting.shift()?.(true);
      }
      return true;
    };
    const live: Live = {
      listener,
      pong: () => {
        asked = null;
      },
      told: () => {
        told += 1;
      },
      end: (failure) => {
        if (finish()) {
          listener.failed(failure);
        }
      },
    };
    if (this.liveRunning >= LIVE_PARALLEL) {
      listener.waiting();
    }
    void (async () => {
      if (!(await this.liveTurn())) {
        return;
      }
      assert(
        this.liveRunning >= 1 && this.liveRunning <= LIVE_PARALLEL,
        `${this.liveRunning} live sessions run, not 1 to ${LIVE_PARALLEL}`,
      );
      const opened = await this.opened();
      if (opened.kind !== "ready" || ended) {
        this.liveRunning -= 1;
        assert(this.liveRunning >= 0, `${this.liveRunning} live sessions run`);
        this.liveWaiting.shift()?.(true);
        if (opened.kind === "failed" && finish()) {
          listener.failed({ kind: "failed", failure: opened.failure });
        }
        return;
      }
      port = opened.port;
      assert(!this.lives.has(key), `live session ${key} is already in lives`);
      this.lives.set(key, live);
      send({ type: "live-start", renderer, ...current });
      for (const message of early.splice(0)) {
        send(message);
      }
      pinged = performance.now();
      watchdog = setInterval(() => {
        const now = performance.now();
        if (told > MOST_TOLD) {
          live.end({
            kind: "failed",
            failure: {
              message: `the renderer sent more than ${MOST_TOLD} messages in ${WATCH_EVERY} ms`,
              file: null,
              line: null,
              column: null,
            },
          });
          return;
        }
        told = 0;
        if (asked !== null && now - asked >= UNRESPONSIVE) {
          live.end({ kind: "unresponsive" });
        } else if (asked === null && now - pinged >= PING_EVERY) {
          asked = now;
          pinged = now;
          send({ type: "ping" });
        }
      }, WATCH_EVERY);
      listener.started();
    })();
    return {
      frame: (time) => send({ type: "frame", time }),
      update: (next, nextContext) => {
        current = { ...current, input: next, context: nextContext };
        send({ type: "update", input: next, context: nextContext });
      },
      resize: (width, height) => {
        current = { ...current, size: { width, height } };
        send({ type: "resize", width, height });
      },
      pointer: (event) => given({ type: "pointer", event }),
      key: (event) => given({ type: "key", event }),
      stop: () => {
        finish();
      },
    };
  }

  release(card: string): void {
    this.fail(card, {
      message: "the drawing was cancelled",
      file: null,
      line: null,
      column: null,
    });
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
    for (const waiting of [...this.waiting.splice(0), ...this.liveWaiting.splice(0)]) {
      waiting(false);
    }
    for (const live of this.lives.values()) {
      live.end({
        kind: "failed",
        failure: problem(CLOSED),
      });
    }
    for (const id of this.pending.keys()) {
      this.finish(id, {
        kind: "failed",
        failure: problem(CLOSED),
      });
    }
    assert(this.lives.size === 0, `${this.lives.size} live sessions outlive the sandbox`);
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

    for (const live of this.lives.values()) {
      live.end({ kind: "failed", failure });
    }
    for (const id of this.pending.keys()) {
      this.finish(id, { kind: "failed", failure });
    }
  }

  private receive(message: FrameMessage): void {
    if (message.type !== "ready" && this.lives.has(message.card)) {
      this.receiveLive(this.lives.get(message.card) as Live, message);
      return;
    }
    switch (message.type) {
      case "visualization":
        if (this.pending.has(message.id)) {
          this.finish(message.id, { kind: "visualization", visualization: message.visualization });
        } else {
          // Its draw was cancelled or timed out; nothing will show its images.
          closeImages(message.visualization);
        }
        break;
      case "frame":
        // Sent before its live drawing ended.
        message.bitmap?.close();
        break;
      case "live": {
        const digest = this.pending.get(message.id)?.digest;
        if (digest !== undefined) {
          this.liveDigests.add(digest);
        }
        this.finish(message.id, { kind: "live" });
        this.release(message.card);
        break;
      }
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
      default:
        break;
    }
  }

  private receiveLive(live: Live, message: FrameMessage): void {
    const { listener } = live;
    if (message.type !== "frame") {
      live.told();
    }
    switch (message.type) {
      case "frame":
        listener.frame(message.bitmap);
        break;
      case "redraw":
        listener.redraw();
        break;
      case "animate":
        listener.animate(message.on);
        break;
      case "caption":
        listener.caption(message.text);
        break;
      case "hint":
        listener.hint(message.text);
        break;
      case "select":
        listener.select(message.path);
        break;
      case "pong":
        live.pong();
        break;
      case "lost":
        live.end({ kind: "lost" });
        break;
      case "loaded":
        if (message.error !== null) {
          live.end({ kind: "failed", failure: message.error });
        }
        break;
      case "error":
        live.end({ kind: "failed", failure: message.error });
        break;
      default:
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

  private liveTurn(): Promise<boolean> {
    if (this.state.kind === "closed") {
      return Promise.resolve(false);
    }
    if (this.liveRunning < LIVE_PARALLEL) {
      this.liveRunning += 1;
      return Promise.resolve(true);
    }
    return new Promise((resolve) => {
      this.liveWaiting.push((go) => {
        if (go) {
          this.liveRunning += 1;
        }
        resolve(go);
      });
    });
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
  return { previous, paths, width, theme, palette: palette() };
}

export function currentTheme(): "light" | "dark" {
  const chosen = document.documentElement.dataset.mode;
  if (chosen === "light" || chosen === "dark") {
    return chosen;
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

let colors: CanvasRenderingContext2D | null = null;

/**
 * A color as #rrggbb, which microscope.color.scale reads. Themes mix colors in OKLab, which a
 * canvas would keep as oklab(…), so draw the color and read it back.
 */
function sixDigits(color: string): string {
  colors ??= document.createElement("canvas").getContext("2d", { willReadFrequently: true });
  if (colors === null) {
    return color;
  }
  colors.clearRect(0, 0, 1, 1);
  colors.fillStyle = "#000000";
  colors.fillStyle = color;
  colors.fillRect(0, 0, 1, 1);
  const [r = 0, g = 0, b = 0] = colors.getImageData(0, 0, 1, 1).data;
  return `#${[r, g, b].map((part) => part.toString(16).padStart(2, "0")).join("")}`;
}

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
  };
  probe.remove();
  return found;
}
