import { expect, test } from "vitest";

import { EngineClient } from "../../src/profiler/engine/client";

/** Written by `just wasm-bench` from crates/microscope-wasm/tests/parity.rs. */
const CAPTURE = "/@fs" + import.meta.env.WASM_BENCH_CAPTURE;

const median = (values: number[]) => values.toSorted((a, b) => a - b)[values.length >> 1] ?? 0;

test("a 10 MB capture opens under 300 ms and slices under 15 ms in the Worker", async () => {
  const engine = new EngineClient();
  try {
    // Warm the Worker and compile the module first: that cost is paid once per page.
    await engine.query(9, "profile", {}).catch(() => null);
    const bytes = await (await fetch(CAPTURE)).arrayBuffer();
    const size = bytes.byteLength;
    expect(size).toBeGreaterThan(10_000_000);

    const wall = performance.now();
    const opened = await engine.open(0, { id: "big", name: "shop-10mb.usprof" }, bytes);
    const openWall = performance.now() - wall;

    const slices: number[] = [];
    const walls: number[] = [];
    const span = 2_000_000_000;
    for (let at = 0; at < 20; at += 1) {
      const start = Math.floor((at / 20) * span * 0.8);
      const range = [start, start + span / 10];
      for (const method of ["profileTree", "profileFunctions"]) {
        const began = performance.now();
        const answer = await engine.query(0, method, { profile: "big", range });
        walls.push(performance.now() - began);
        slices.push(answer.ms);
      }
    }
    const whole = await engine.query(0, "profileTree", { profile: "big" });
    const report = {
      bytes: size,
      openMs: Math.round(opened.ms),
      openWallMs: Math.round(openWall),
      sliceMedianMs: Number(median(slices).toFixed(2)),
      sliceMaxMs: Number(Math.max(...slices).toFixed(2)),
      sliceWallMedianMs: Number(median(walls).toFixed(2)),
      wholeTreeMs: Number(whole.ms.toFixed(2)),
      wasmMemoryMb: Math.round(engine.memory / 1e6),
    };
    // oxlint-disable-next-line no-console -- the benchmark reports its numbers
    console.log(`wasm bench ${JSON.stringify(report)}`);
    expect(openWall).toBeLessThan(300);
    expect(median(walls)).toBeLessThan(15);
  } finally {
    engine.terminate();
  }
}, 60_000);
