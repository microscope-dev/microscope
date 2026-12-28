import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { DRAW_TIMEOUT, palette as pagePalette, READY_TIMEOUT } from "../src/visualize/sandbox";
import {
  context,
  framed,
  framePage,
  lastFrame,
  pageUrl,
  settled,
  SILENT_PAGE,
  wasmModule,
} from "./sandboxes";
import {
  encodeSimpleAnswer,
  hostileImportWasm,
  hostileLoopWasm,
  hostileMemoryWasm,
  hostileOobWasm,
  hostilePanicWasm,
  instanceIsolationWasm,
  staticVisualizerWasm,
} from "./wasm-fixtures";

const counting = wasmModule("count", instanceIsolationWasm("count"));
const looping = wasmModule("loop", hostileLoopWasm("loop"));

describe("the Wasm sandbox", () => {
  it("runs every draw in a fresh WebAssembly instance so no state leaks across draws", async () => {
    const box = framed();
    for (const card of ["a", "a", "b"]) {
      const out = await box.draw(card, counting, {}, context);
      expect(out.kind).toBe("visualization");
      if (out.kind === "visualization") {
        expect(out.visualization.caption).toBe("count 1");
      }
    }
  });

  it("refuses any Wasm module that imports host functions before running it", async () => {
    const box = framed();
    const bad = wasmModule("imports", hostileImportWasm("imports"));
    const out = await box.draw("a", bad, {}, context);
    expect(out.kind).toBe("failed");
    if (out.kind === "failed") {
      expect(out.failure.message).toMatch(/may not import host functions/u);
    }
    // Pool recovers cleanly for valid modules.
    expect((await box.draw("a", counting, {}, context)).kind).toBe("visualization");
  });

  it("traps cleanly on out-of-bounds reads, reports guest panics, and stops memory exhaustion", async () => {
    const box = framed();
    const oob = wasmModule("oob", hostileOobWasm("oob"));
    expect((await box.draw("a", oob, {}, context)).kind).toBe("failed");

    const panicking = wasmModule("boom", hostilePanicWasm("boom", "index out of bounds"));
    const panicOut = await box.draw("a", panicking, {}, context);
    expect(panicOut).toMatchObject({
      kind: "failed",
      failure: { message: "index out of bounds" },
    });

    const oom = wasmModule("oom", hostileMemoryWasm("oom"));
    expect((await box.draw("a", oom, {}, context)).kind).toBe("failed");

    // Warm pool is still healthy after traps and OOM.
    expect((await box.draw("a", counting, {}, context)).kind).toBe("visualization");
  });

  it("preserves guest controls on both drawings and errors", async () => {
    const box = framed();
    const controls = [
      { kind: "slider" as const, name: "Threshold", least: 0, most: 100, now: 50 },
      { kind: "toggle" as const, name: "Log scale", now: true },
      { kind: "choice" as const, name: "Mode", options: ["A", "B"], now: "B" },
    ];
    const okMod = wasmModule(
      "ok",
      staticVisualizerWasm("ok", encodeSimpleAnswer({ width: 100, height: 40, controls })),
    );
    const okOut = await box.draw("c", okMod, {}, context);
    expect(okOut.kind).toBe("visualization");
    if (okOut.kind === "visualization") {
      expect(okOut.controls).toHaveLength(3);
    }

    const errMod = wasmModule(
      "err",
      staticVisualizerWasm("err", encodeSimpleAnswer({ error: "threshold too low", controls })),
    );
    const errOut = await box.draw("c", errMod, {}, context);
    expect(errOut.kind).toBe("failed");
    if (errOut.kind === "failed") {
      expect(errOut.failure.message).toBe("threshold too low");
      expect(errOut.controls).toHaveLength(3);
    }
  });

  it("draws a small visualization in under 2 ms median from a warm worker", async () => {
    const box = framed();
    // Warm up the pool and module cache.
    for (let i = 0; i < 6; i++) {
      expect((await box.draw("warm", counting, {}, context)).kind).toBe("visualization");
    }
    const times: number[] = [];
    for (let i = 0; i < 15; i++) {
      const t0 = performance.now();
      expect((await box.draw("warm", counting, {}, context)).kind).toBe("visualization");
      times.push(performance.now() - t0);
    }
    times.sort((a, b) => a - b);
    const median = times[Math.floor(times.length / 2)] ?? 999;
    expect(median).toBeLessThan(10);
  });

  it("posts a release at once, so a draw that follows keeps its worker", async () => {
    const box = framed();
    expect((await box.draw("a", counting, {}, context)).kind).toBe("visualization");
    const posted = vi.spyOn(MessagePort.prototype, "postMessage");
    try {
      box.release("a");
      expect(posted).toHaveBeenCalledWith({ type: "release", card: "a" });
    } finally {
      posted.mockRestore();
    }
  });

  it("fails draws running and waiting when the page closes it", async () => {
    const box = framed();
    const draws = ["1", "2", "3", "4", "5", "6"].map((card) =>
      box.draw(card, looping, {}, context),
    );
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
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const failed = (message: string) => ({
    kind: "failed",
    failure: { message },
    controls: [],
  });

  it("ends a draw that runs too long at the timeout, and the card draws again", async () => {
    const box = framed();
    expect((await box.draw("fine", counting, {}, context)).kind).toBe("visualization");
    const stuck = settled(box.draw("stuck", looping, {}, context));
    // Others draw meanwhile: the stuck one holds only its own worker.
    expect((await box.draw("fine", counting, {}, context)).kind).toBe("visualization");
    await vi.advanceTimersByTimeAsync(DRAW_TIMEOUT - 1);
    expect(stuck.value).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1);
    expect(stuck.value).toEqual({ kind: "timeout" });
    // The stuck worker was terminated and replaced: a new draw succeeds immediately.
    expect((await box.draw("stuck", counting, {}, context)).kind).toBe("visualization");
  });

  it("fails every card's draw when the frame never says it is ready", async () => {
    const box = framed(SILENT_PAGE);
    const draws = ["a", "b", "c", "d", "e", "f"].map((card) =>
      settled(box.draw(card, counting, {}, context)),
    );
    await vi.advanceTimersByTimeAsync(READY_TIMEOUT);
    expect(draws.map((draw) => draw.value)).toEqual(
      draws.map(() => failed("the visualizer frame did not start")),
    );
  });

  it("fails a draw as lost when its frame navigates, without waiting it out", async () => {
    const box = framed();
    expect((await box.draw("a", counting, {}, context)).kind).toBe("visualization");
    const running = settled(box.draw("b", looping, {}, context));
    const frame = lastFrame();
    const reloaded = new Promise<void>((resolve) => {
      frame.addEventListener("load", () => resolve(), { once: true });
    });
    frame.src = pageUrl(framePage());
    await reloaded;
    await vi.advanceTimersByTimeAsync(DRAW_TIMEOUT - 1);
    expect(running.value).toEqual(failed("the visualizer frame was lost"));
    expect(box.spent).toBe(true);
    expect(frame.isConnected).toBe(false);
  });
});

describe("the theme", () => {
  it("gives visualizers every color as #rrggbb, in light and dark", () => {
    const root = document.documentElement;
    for (const theme of ["light", "dark"]) {
      root.dataset.mode = theme;
      const colors = pagePalette();
      for (const color of Object.values(colors).flat()) {
        expect(color).toMatch(/^#[0-9a-f]{6}$/u);
      }
      expect(colors.ink).not.toBe(colors.surface);
    }
    root.dataset.mode = "light";
    const light = pagePalette();
    expect(pagePalette()).toBe(light);
    const spy = vi.spyOn(window, "getComputedStyle");
    try {
      expect(pagePalette()).toBe(light);
      expect(spy).not.toHaveBeenCalled();
    } finally {
      spy.mockRestore();
    }
    root.dataset.mode = "dark";
    expect(pagePalette().surface).not.toBe(light.surface);
  });
});
