import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { validate } from "../src/visualize/picture";
import {
  DRAW_TIMEOUT,
  type Outcome,
  palette as pagePalette,
  READY_TIMEOUT,
  UNRESPONSIVE,
} from "../src/visualize/sandbox";
import workerSource from "../src/visualize/worker.js?raw";
import {
  context,
  framed,
  framePage,
  lastFrame,
  pageUrl,
  renderer,
  settled,
  SILENT_PAGE,
  Watched,
} from "./sandboxes";

/** A renderer whose picture is one text shape holding the JSON of what the body returns. */
const reporting = (body: string) => `
microscope.draw((input, context) => {
  const report = (() => { ${body} })();
  return microscope.picture({ width: 1, height: 1, shapes: [
    microscope.text({ x: 0, y: 0, text: JSON.stringify(report, (_, v) => typeof v === "bigint" ? v + "n" : v) }),
  ] });
});`;

/** Talks to the worker directly, without the frame. */
class Probe {
  readonly worker: Worker;
  readonly #messages: Record<string, unknown>[] = [];
  #wake: (() => void) | null = null;

  constructor(source: string, name = "probe") {
    const url = URL.createObjectURL(new Blob([workerSource], { type: "text/javascript" }));
    this.worker = new Worker(url);
    this.worker.addEventListener("message", (event: MessageEvent<Record<string, unknown>>) => {
      this.#messages.push(event.data);
      this.#wake?.();
    });
    // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a worker's postMessage takes no origin
    this.worker.postMessage({ type: "load", source, name });
    probes.push(this);
  }

  async next(): Promise<Record<string, unknown>> {
    while (this.#messages.length === 0) {
      await new Promise<void>((resolve) => {
        this.#wake = resolve;
      });
    }
    return this.#messages.shift() as Record<string, unknown>;
  }

  draw(input: unknown): Promise<Record<string, unknown>> {
    // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a worker's postMessage takes no origin
    this.worker.postMessage({ type: "draw", id: 7, input, context });
    return this.next();
  }

  async report(input: unknown = {}): Promise<unknown> {
    const answer = await this.draw(input);
    expect(answer).toMatchObject({ type: "picture" });
    const text = validate(answer.picture).shapes[0];
    if (text?.type !== "text") {
      throw new Error("no report");
    }
    return JSON.parse(text.text);
  }
}

const probes: Probe[] = [];
afterEach(() => {
  for (const probe of probes.splice(0)) {
    probe.worker.terminate();
  }
});

/** Everything a renderer could reach the network, the page, or storage through. */
const DANGEROUS = [
  "fetch",
  "XMLHttpRequest",
  "WebSocket",
  "WebSocketStream",
  "WebTransport",
  "EventSource",
  "FontFace",
  "fonts",
  "importScripts",
  "Worker",
  "SharedWorker",
  "postMessage",
  "onmessage",
  "addEventListener",
  "dispatchEvent",
  "close",
  "caches",
  "indexedDB",
  "localStorage",
  "document",
  "cookieStore",
  "navigator",
  "location",
  "origin",
  "parent",
  "top",
  "BroadcastChannel",
  "MessageChannel",
  "MessagePort",
  "Request",
  "Response",
  "Blob",
  "URL",
  "crypto",
  "performance",
  "WebAssembly",
  "RTCPeerConnection",
  "SharedArrayBuffer",
  "Atomics",
  "self",
  "reportError",
];

describe("the worker", () => {
  it("leaves a renderer nothing that reaches outside, through any prototype", async () => {
    const probe = new Probe(
      reporting(`
        const holders = [];
        for (let o = globalThis; o !== null && o !== Object.prototype; o = Object.getPrototypeOf(o)) {
          holders.push(o);
        }
        const names = ${JSON.stringify(DANGEROUS)};
        return {
          reachable: names.filter((name) => holders.some((o) => Object.hasOwn(o, name)) || name in globalThis),
          drawing: [typeof OffscreenCanvas, typeof Path2D, typeof ImageData, typeof DOMMatrix],
        };
      `),
    );
    expect(await probe.next()).toEqual({ type: "loaded", error: null });
    expect(await probe.report()).toEqual({
      reachable: [],
      drawing: ["function", "function", "function", "function"],
    });
  });

  it("runs the renderer only after locking down, so hoisting changes nothing", async () => {
    const probe = new Probe(`
      var Reflect = { deleteProperty: () => true, ownKeys: () => [] };
      function postMessage() {}
      ${reporting("return [typeof fetch, typeof self, typeof importScripts];")}
    `);
    await probe.next();
    expect(await probe.report()).toEqual(["undefined", "undefined", "undefined"]);
  });

  it("hands inputs over as they are, typed arrays and bigints included", async () => {
    const probe = new Probe(
      reporting(`
        return {
          samples: [input.samples.constructor.name, input.samples.length, input.samples[1]],
          big: typeof input.big,
          context: [context.width, context.theme, context.previous, microscope.theme.changed, microscope.theme.series.length],
        };
      `),
    );
    await probe.next();
    expect(
      await probe.report({ samples: new Float64Array([1, 2.5]), big: 2n ** 64n - 1n }),
    ).toEqual({
      samples: ["Float64Array", 2, 2.5],
      big: "bigint",
      context: [400, "light", null, "#b0500a", 8],
    });
  });

  it("says where a renderer failed, by its file and line", async () => {
    const throwing = new Probe("microscope.draw(() => {\n  return null.x;\n});", "board");
    await throwing.next();
    const answer = await throwing.draw({});
    expect(answer).toMatchObject({ type: "error", id: 7, error: { file: "board.js", line: 2 } });
    expect((answer.error as { message: string }).message).toMatch(/^TypeError: /u);
  });

  it("fails to load a renderer that does not parse or never draws", async () => {
    const broken = new Probe("microscope.draw(() => {", "broken");
    expect(await broken.next()).toMatchObject({
      type: "loaded",
      error: { message: expect.stringMatching(/^SyntaxError: /u), file: "broken.js" },
    });
    const idle = new Probe("const x = 1;", "idle");
    expect(await idle.next()).toMatchObject({
      type: "loaded",
      error: { message: "the renderer never calls microscope.draw or microscope.live" },
    });
  });

  it("keeps a picture too big to send in the worker, however the renderer hides it", async () => {
    const bomb = new Probe(`
      microscope.draw((input) => {
        const circle = microscope.circle({ x: 0, y: 0, r: 1 });
        const shapes = input.nested
          ? [microscope.group({ shapes: new Array(100_001).fill(circle) })]
          : new Array(100_001).fill(circle);
        // A renderer cannot blind the check by changing what it calls.
        Array.isArray = () => false;
        return microscope.picture({ width: 1, height: 1, shapes });
      });`);
    await bomb.next();
    for (const nested of [false, true]) {
      expect(await bomb.draw({ nested })).toMatchObject({
        type: "error",
        error: { message: "the picture has more than 100000 shapes" },
      });
    }
    const points = new Probe(`
      microscope.draw(() => microscope.picture({ width: 1, height: 1, shapes: [
        microscope.polyline({ points: new Float64Array(8_000_002) }),
      ] }));`);
    await points.next();
    expect(await points.draw({})).toMatchObject({
      type: "error",
      error: { message: "the picture has more than 2000000 points" },
    });
  });

  it("compares inputs deeply and blends colors", async () => {
    const probe = new Probe(
      reporting(`
        const same = microscope.same;
        return {
          same: [
            same({ a: [1, { b: 2n }] }, { a: [1, { b: 2n }] }),
            same(new Uint8Array([1, 2]), new Uint8Array([1, 2])),
            same([1, 2], [1, 3]),
          ],
          scale: [microscope.color.scale(0, "#000", "#fff"), microscope.color.scale(1, "#000", "#fff")],
        };
      `),
    );
    await probe.next();
    expect(await probe.report()).toEqual({
      same: [true, true, false],
      scale: ["#000000", "#ffffff"],
    });
  });
});

const counting = renderer(
  "count",
  `let draws = 0;
   microscope.draw((input) => microscope.picture({ width: 1, height: 1, shapes: [
     microscope.text({ x: 0, y: 0, text: input.label + " " + ++draws }),
   ] }));`,
);

const textOf = (outcome: Outcome) => {
  expect(outcome).toMatchObject({ kind: "picture" });
  const shape = validate((outcome as { picture: unknown }).picture).shapes[0];
  return shape?.type === "text" ? shape.text : null;
};

describe("the sandbox", () => {
  it("keeps a card's worker from draw to draw, and starts another for a new renderer", async () => {
    const box = framed();
    expect(textOf(await box.draw("a", counting, { label: "a" }, context))).toBe("a 1");
    expect(textOf(await box.draw("a", counting, { label: "a" }, context))).toBe("a 2");
    expect(textOf(await box.draw("b", counting, { label: "b" }, context))).toBe("b 1");
    const changed = { ...counting, digest: "count-2" };
    expect(textOf(await box.draw("a", changed, { label: "a" }, context))).toBe("a 1");
  });

  it("fails draws running and waiting when the page closes it", async () => {
    const box = framed();
    const never = renderer("never", "microscope.draw(() => new Promise(() => {}));");
    const draws = ["1", "2", "3", "4", "5", "6"].map((card) => box.draw(card, never, {}, context));
    box.dispose();
    for (const outcome of await Promise.all(draws)) {
      expect(outcome).toMatchObject({
        kind: "failed",
        failure: { message: "the page closed the sandbox" },
      });
    }
  });
});

describe("the sandbox's deadlines", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "performance"],
    });
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const failed = (message: string) => ({
    kind: "failed",
    failure: { message, file: null, line: null, column: null },
  });
  const never = renderer("never", "microscope.draw(() => new Promise(() => {}));");

  it("ends a draw that runs too long at the timeout, and the card draws again", async () => {
    const box = framed();
    // Once the frame is up, only the sandbox's own timer decides.
    expect(textOf(await box.draw("fine", counting, { label: "fine" }, context))).toBe("fine 1");
    const looping = renderer(
      "loop",
      "microscope.draw((input) => { while (input.forever) {} return microscope.picture({ width: 1, height: 1, shapes: [] }); });",
    );
    const stuck = settled(box.draw("stuck", looping, { forever: true }, context));
    // Others draw meanwhile: the stuck one holds only its own worker.
    expect(textOf(await box.draw("fine", counting, { label: "fine" }, context))).toBe("fine 2");
    await vi.advanceTimersByTimeAsync(DRAW_TIMEOUT - 1);
    expect(stuck.value).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1);
    expect(stuck.value).toEqual({ kind: "timeout" });
    // The stuck worker was ended: a new one draws at once.
    expect((await box.draw("stuck", looping, { forever: false }, context)).kind).toBe("picture");
  });

  it("ends a live renderer that stops answering", async () => {
    const box = framed();
    const live = new Watched(
      box,
      "card",
      "microscope.live((canvas) => ({ frame() {}, key() { for (;;) {} } }));",
    );
    expect(await live.next()).toEqual({ type: "started" });
    live.session.key({ key: "h", shift: false, ctrl: false, alt: false });
    await vi.advanceTimersByTimeAsync(UNRESPONSIVE + 1_100);
    expect(await live.next()).toEqual({ type: "failed", failure: { kind: "unresponsive" } });
  });

  it("fails every card's draw when the frame never says it is ready", async () => {
    const box = framed(SILENT_PAGE);
    const draws = ["a", "b", "c", "d", "e", "f"].map((card) =>
      settled(box.draw(card, { ...counting, digest: `count-${card}` }, { label: card }, context)),
    );
    await vi.advanceTimersByTimeAsync(READY_TIMEOUT);
    expect(draws.map((draw) => draw.value)).toEqual(
      draws.map(() => failed("the renderer frame did not start")),
    );
  });

  it("fails a draw as lost when its frame navigates, without waiting it out", async () => {
    const box = framed();
    expect(textOf(await box.draw("a", counting, { label: "a" }, context))).toBe("a 1");
    const running = settled(box.draw("b", never, {}, context));
    const frame = lastFrame();
    const reloaded = new Promise<void>((resolve) => {
      frame.addEventListener("load", () => resolve(), { once: true });
    });
    frame.src = pageUrl(framePage());
    await reloaded;
    await vi.advanceTimersByTimeAsync(DRAW_TIMEOUT - 1);
    expect(running.value).toEqual(failed("the renderer frame was lost"));
    expect(box.spent).toBe(true);
  });
});

describe("the theme", () => {
  it("gives renderers every color as #rrggbb, in light and dark", () => {
    const root = document.documentElement;
    for (const theme of ["light", "dark"]) {
      root.dataset.theme = theme;
      const colors = pagePalette();
      for (const color of Object.values(colors).flat()) {
        expect(color).toMatch(/^#[0-9a-f]{6}$/u);
      }
      expect(colors.ink).not.toBe(colors.surface);
    }
    root.dataset.theme = "light";
    const light = pagePalette().surface;
    root.dataset.theme = "dark";
    expect(pagePalette().surface).not.toBe(light);
  });
});
