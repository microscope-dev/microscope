import { afterEach } from "vitest";

import frameSource from "../src/visualize/frame.js?raw";
import {
  type DrawContext,
  type Palette,
  Sandbox,
  type VisualModule,
} from "../src/visualize/sandbox";
// oxlint-disable-next-line import/default -- Vite `?raw` imports the module's source text as default
import sectionSource from "../src/visualize/section.js?raw";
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

const sandboxes: Sandbox[] = [];
afterEach(() => {
  for (const each of sandboxes.splice(0)) {
    each.dispose();
  }
});

export const pageUrl = (page: string) =>
  URL.createObjectURL(new Blob([page], { type: "text/html" }));

const defaultWorker = `${sectionSource.replaceAll(/^export /gmu, "")}\n${workerSource}`;

/** The page src/web/frame.rs serves, from the same two scripts. */
export const framePage = (worker: string = defaultWorker) =>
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

let nextDigest = 1;
export const wasmModule = (name: string, wasm: Uint8Array, digest?: string): VisualModule => ({
  name,
  digest: digest ?? `test-digest-${nextDigest++}`,
  wasm,
});
