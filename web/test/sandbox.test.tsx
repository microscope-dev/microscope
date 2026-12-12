import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import ses from "../node_modules/ses/dist/ses.umd.min.js?raw";
import {
  DRAW_TIMEOUT,
  type Outcome,
  palette as pagePalette,
  READY_TIMEOUT,
  UNRESPONSIVE,
} from "../src/visualize/sandbox";
import { validate } from "../src/visualize/visualization";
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

/** A renderer whose visualization is one text shape holding the JSON of what the body returns. */
const reporting = (body: string) => `
microscope.draw((input, context) => {
  const report = (() => { ${body} })();
  return microscope.visualization({ width: 1, height: 1, shapes: [
    microscope.text({ x: 0, y: 0, text: JSON.stringify(report, (_, v) => typeof v === "bigint" ? v + "n" : v) }),
  ] });
});`;

/** Talks to the worker directly, without the frame. */
class Probe {
  readonly worker: Worker;
  readonly #messages: Record<string, unknown>[] = [];
  #wake: (() => void) | null = null;

  constructor(source: string, name = "probe") {
    const url = URL.createObjectURL(
      new Blob([ses, "\n;", workerSource], { type: "text/javascript" }),
    );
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
    expect(answer).toMatchObject({ type: "visualization" });
    const text = validate(answer.visualization).shapes[0];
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
  "setInterval",
  "setTimeout",
  "console",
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
      drawing: ["undefined", "undefined", "undefined", "undefined"],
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

  it("keeps a visualization too big to send in the worker, however the renderer hides it", async () => {
    const bomb = new Probe(`
      microscope.draw((input) => {
        const circle = microscope.circle({ x: 0, y: 0, r: 1 });
        const shapes = input.nested
          ? [microscope.group({ shapes: new Array(100_001).fill(circle) })]
          : new Array(100_001).fill(circle);
        // A renderer cannot blind the check by changing what it calls.
        if (Reflect.set(Array, "isArray", () => false)) throw Error("mutable Array");
        return microscope.visualization({ width: 1, height: 1, shapes });
      });`);
    await bomb.next();
    for (const nested of [false, true]) {
      expect(await bomb.draw({ nested })).toMatchObject({
        type: "error",
        error: { message: "the visualization has more than 100000 shapes" },
      });
    }
    const points = new Probe(`
      microscope.draw(() => microscope.visualization({ width: 1, height: 1, shapes: [
        microscope.polyline({ points: new Float64Array(8_000_002) }),
      ] }));`);
    await points.next();
    expect(await points.draw({})).toMatchObject({
      type: "error",
      error: { message: "the visualization has more than 2000000 points" },
    });
  });

  it("sends only a copy of the visualization, read once and within the page's budgets", async () => {
    const probe = new Probe(`
      microscope.draw((input) => {
        const circle = microscope.circle({ x: 0, y: 0, r: 1 });
        const visualization = (shapes, extra) => microscope.visualization({ width: 1, height: 1, shapes, ...extra });
        switch (input.kind) {
          case "deep": {
            // Past the depth the page checks, a check that stopped there would miss these.
            let shapes = new Array(100_001).fill(circle);
            for (let depth = 0; depth < 40; depth++) {
              shapes = [microscope.group({ shapes })];
            }
            return visualization(shapes);
          }
          case "getter": {
            let reads = 0;
            return {
              type: "visualization",
              width: 1,
              height: 1,
              get shapes() {
                reads += 1;
                return reads === 1 ? [] : new Array(200_000).fill(circle);
              },
            };
          }
          case "extra":
            return visualization([], { bomb: new Uint8Array(64 * 1024 * 1024) });
          case "pixels":
            return visualization([microscope.image({
              x: 0, y: 0, width: 1, height: 1, columns: 4096, rows: 4097,
              pixels: new Uint8ClampedArray(4096 * 4097 * 4),
            })]);
          case "text": {
            const title = "x".repeat(4096);
            return visualization(Array.from({ length: 2100 }, () => microscope.circle({ x: 0, y: 0, r: 1, title })));
          }
          case "sparse":
            return visualization(new Array(2));
        }
      });`);
    await probe.next();
    const refused = async (kind: string) => {
      const answer = await probe.draw({ kind });
      expect(answer).toMatchObject({ type: "error" });
      return (answer.error as { message: string }).message;
    };
    const sent = async (kind: string) => {
      const answer = await probe.draw({ kind });
      expect(answer).toMatchObject({ type: "visualization" });
      return answer.visualization as Record<string, unknown>;
    };
    expect(await refused("deep")).toMatch(/ › shape 0 \(group\): groups nest more than 32 deep$/u);
    expect((await sent("getter")).shapes).toEqual([]);
    const extra = await sent("extra");
    expect(extra.bomb).toBeNull();
    expect(() => validate(extra)).toThrow("the visualization: `bomb` is not one of its properties");
    expect(await refused("pixels")).toBe(
      "the visualization's images hold more than 16777216 pixels",
    );
    expect(await refused("text")).toBe(
      "the visualization holds more than 8388608 characters of text",
    );
    const sparse = (await sent("sparse")).shapes as unknown[];
    expect([0 in sparse, 1 in sparse]).toEqual([true, true]);
  });

  it("moves a visualization's images to the page instead of copying them", async () => {
    const probe = new Probe(`
      let kept = null;
      microscope.draw(() => {
        if (kept !== null) {
          return microscope.visualization({ width: 1, height: 1, shapes: [], caption: String(kept.width) });
        }
        const canvas = microscope.canvas(3, 2);
        canvas.getContext("2d").fillRect(0, 0, 3, 2);
        const shape = microscope.image({ x: 0, y: 0, width: 1, height: 1, canvas });
        kept = shape.rendered;
        // The same image twice moves once.
        return microscope.visualization({ width: 1, height: 1, shapes: [shape, shape] });
      });`);
    await probe.next();
    const first = await probe.draw({});
    expect(first).toMatchObject({ type: "visualization" });
    const [shown] = validate(first.visualization).shapes;
    expect(shown?.type === "image" && "rendered" in shown ? shown.rendered.width : null).toBe(3);
    // Moved, the worker's own handle is left empty.
    expect(await probe.draw({})).toMatchObject({
      type: "visualization",
      visualization: { caption: "0" },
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
   microscope.draw((input) => microscope.visualization({ width: 1, height: 1, shapes: [
     microscope.text({ x: 0, y: 0, text: input.label + " " + ++draws }),
   ] }));`,
);

const textOf = (outcome: Outcome) => {
  expect(outcome).toMatchObject({ kind: "visualization" });
  const shape = validate((outcome as { visualization: unknown }).visualization).shapes[0];
  return shape?.type === "text" ? shape.text : null;
};

describe("the sandbox", () => {
  it("runs every draw in a worker of its own", async () => {
    const box = framed();
    expect(textOf(await box.draw("a", counting, { label: "a" }, context))).toBe("a 1");
    expect(textOf(await box.draw("a", counting, { label: "a" }, context))).toBe("a 1");
    expect(textOf(await box.draw("b", counting, { label: "b" }, context))).toBe("b 1");
  });

  it("ends a draw's worker once it draws or throws, so nothing it leaves runs on", async () => {
    const box = framed();
    const leaving = renderer(
      "leaving",
      `microscope.draw((input) => {
         if (typeof setInterval !== "undefined") throw Error("exposed timer");
         if (input.fail) {
           throw new Error("failed");
         }
         return microscope.visualization({ width: 1, height: 1, shapes: [] });
       });`,
    );
    for (const fail of [false, false, true, false]) {
      expect((await box.draw("a", leaving, { fail }, context)).kind).toBe(
        fail ? "failed" : "visualization",
      );
    }
  });

  it("ends a draw's worker as soon as the draw settles", async () => {
    // The frame tells this page each time it ends a worker.
    const page = framePage().replace(
      "<script>",
      `<script>
        Worker = class extends Worker {
          terminate() {
            super.terminate();
            parent.postMessage("ended", "*");
          }
        };
      </script><script>`,
    );
    const ended = new Promise<void>((resolve) => {
      window.addEventListener("message", function heard(event) {
        if (event.data === "ended") {
          window.removeEventListener("message", heard);
          resolve();
        }
      });
    });
    const box = framed(page);
    expect(textOf(await box.draw("a", counting, { label: "a" }, context))).toBe("a 1");
    await ended;
  });

  it("posts a release at once, so a draw that follows keeps its new worker", async () => {
    const box = framed();
    expect(textOf(await box.draw("a", counting, { label: "a" }, context))).toBe("a 1");
    const posted = vi.spyOn(MessagePort.prototype, "postMessage");
    try {
      box.release("a");
      expect(posted).toHaveBeenCalledWith({ type: "release", card: "a" });
    } finally {
      posted.mockRestore();
    }
  });

  it("ends a live drawing whose canvas grows past what the page shows", async () => {
    const box = framed();
    const live = new Watched(
      box,
      "card",
      `microscope.live((canvas) => {
         canvas.width = 5000;
         canvas.getContext("2d");
         return { frame() {} };
       });`,
    );
    expect(await live.next()).toEqual({ type: "started" });
    live.session.frame(0);
    expect(await live.next()).toMatchObject({
      type: "failed",
      failure: {
        kind: "failed",
        failure: {
          message: "the canvas is 5000 × 40; a live drawing is at most 4096 pixels a side",
        },
      },
    });
  });

  it("hands a live renderer its messages however it changes Set", async () => {
    const box = framed();
    const live = new Watched(
      box,
      "card",
      `if (Reflect.set(Set.prototype, "has", () => false)) throw Error("mutable Set");
       microscope.live(() => ({ frame() { microscope.caption("drew"); } }));`,
    );
    expect(await live.next()).toEqual({ type: "started" });
    live.session.frame(0);
    expect(await live.next()).toEqual({ type: "caption", text: "drew" });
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
      "microscope.draw((input) => { while (input.forever) {} return microscope.visualization({ width: 1, height: 1, shapes: [] }); });",
    );
    const stuck = settled(box.draw("stuck", looping, { forever: true }, context));
    // Others draw meanwhile: the stuck one holds only its own worker.
    expect(textOf(await box.draw("fine", counting, { label: "fine" }, context))).toBe("fine 1");
    await vi.advanceTimersByTimeAsync(DRAW_TIMEOUT - 1);
    expect(stuck.value).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1);
    expect(stuck.value).toEqual({ kind: "timeout" });
    // The stuck worker was ended: a new one draws at once.
    expect((await box.draw("stuck", looping, { forever: false }, context)).kind).toBe(
      "visualization",
    );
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

  it("ends a hung live renderer even when it hooks Promise.prototype.then", async () => {
    const box = framed();
    // The hook would answer the ping at once, though the frame before it never ends.
    const live = new Watched(
      box,
      "card",
      `const then = Promise.prototype.then;
       if (Reflect.set(Promise.prototype, "then", function (done, failed) {
         if (String(done).includes("pong")) {
           done();
           return this;
         }
         return then.call(this, done, failed);
       })) throw Error("mutable Promise");
       microscope.live(() => ({ frame: () => new Promise(() => {}) }));`,
    );
    expect(await live.next()).toEqual({ type: "started" });
    live.session.frame(0);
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
    expect(frame.isConnected).toBe(false);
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
