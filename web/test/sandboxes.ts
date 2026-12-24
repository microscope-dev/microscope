import { afterEach } from "vitest";

import frameSource from "../src/visualize/frame.js?raw";
import {
  type DrawContext,
  type LiveContext,
  type LiveFailure,
  type LiveListener,
  type LiveSession,
  type Palette,
  Sandbox,
} from "../src/visualize/sandbox";
import workerSource from "../src/visualize/worker.js?raw";

/** Fixed colors, so tests never depend on the stylesheet. */
export const palette: Palette = {
  ink: "#161d29",
  ink2: "#475264",
  ink3: "#5d6879",
  paper: "#f5f6f8",
  surface: "#ffffff",
  line: "#dce1e8",
  accent: "#2750c4",
  changed: "#b0500a",
  good: "#1d7a46",
  bad: "#b3261e",
  series: ["#4e79a7", "#f28e2b", "#e15759", "#76b7b2", "#59a14f", "#edc948", "#b07aa1", "#ff9da7"],
  heat: ["#eef3fa", "#d3e0f3", "#a9c3e8", "#7ba2d9", "#4e7fc6", "#2d5fae", "#174a8b"],
};

export const context: DrawContext = {
  previous: null,
  paths: {},
  width: 400,
  theme: "light",
  palette,
  utc: true,
};

export const liveContext: LiveContext = { ...context, width: 40, height: 20 };

const sandboxes: Sandbox[] = [];
afterEach(() => {
  for (const each of sandboxes.splice(0)) {
    each.dispose();
  }
});

export const pageUrl = (page: string) =>
  URL.createObjectURL(new Blob([page], { type: "text/html" }));

/** The page src/web/frame.rs serves, from the same two scripts. */
export const framePage = (worker: string = workerSource) =>
  `<!doctype html><meta charset="utf-8"><script>const WORKER_SOURCE = ${JSON.stringify(worker).replaceAll("<", "\\u003c")};\n${frameSource}</script>`;

export function framed(page: string = framePage()): Sandbox {
  const created = new Sandbox(pageUrl(page));
  sandboxes.push(created);
  return created;
}

export function lastFrame(): HTMLIFrameElement {
  const frames = document.querySelectorAll<HTMLIFrameElement>('iframe[title="renderers"]');
  const frame = frames.item(frames.length - 1);
  if (frame === null) {
    throw new Error("no sandbox frame");
  }
  return frame;
}

/** A promise's value once it settles, read without awaiting, for fake-timer tests. */
export function settled<T>(promise: Promise<T>): { value: T | undefined } {
  const state = { value: undefined as T | undefined };
  promise.then(
    (value) => {
      state.value = value;
      return value;
    },
    () => {},
  );
  return state;
}

export const SILENT_PAGE = "<!doctype html><title>silent</title>";

export const renderer = (name: string, source: string) => ({ name, digest: name, source });

type Heard =
  | { type: "waiting" | "started" | "redraw" }
  | { type: "frame"; bitmap: ImageBitmap | null }
  | { type: "animate"; on: boolean }
  | { type: "caption"; text: string }
  | { type: "hint"; text: string | null }
  | { type: "select"; path: string }
  | { type: "failed"; failure: LiveFailure };

/** A live session whose listener calls a test reads one at a time. */
export class Watched {
  readonly session: LiveSession;
  readonly #heard: Heard[] = [];
  #wake: (() => void) | null = null;

  constructor(box: Sandbox, card: string, source: string, input: unknown = {}) {
    const hear = (message: Heard) => {
      this.#heard.push(message);
      this.#wake?.();
    };
    const listener: LiveListener = {
      waiting: () => hear({ type: "waiting" }),
      started: () => hear({ type: "started" }),
      frame: (bitmap) => hear({ type: "frame", bitmap }),
      redraw: () => hear({ type: "redraw" }),
      animate: (on) => hear({ type: "animate", on }),
      caption: (text) => hear({ type: "caption", text }),
      hint: (text) => hear({ type: "hint", text }),
      select: (path) => hear({ type: "select", path }),
      failed: (failure) => hear({ type: "failed", failure }),
    };
    this.session = box.live(
      card,
      renderer("live", source),
      input,
      liveContext,
      {
        width: 80,
        height: 40,
      },
      listener,
    );
  }

  async next(): Promise<Heard> {
    while (this.#heard.length === 0) {
      await new Promise<void>((resolve) => {
        this.#wake = resolve;
      });
    }
    return this.#heard.shift() as Heard;
  }
}
