import { expect, test } from "vitest";

import wasmUrl from "../../generated/microscope.wasm?url";
import { EngineClient } from "../../src/profiler/engine/client";
import { createEngine } from "../../src/profiler/engine/engine";
import { costsOf, expectBudget, measure, PERF, repeated } from "../perf";

/** Written by `just wasm-bench-capture` from crates/microscope-wasm/tests/parity.rs. */
const CAPTURE = "/@fs" + import.meta.env.WASM_BENCH_CAPTURE;

async function capture(): Promise<ArrayBuffer> {
  const reply = await fetch(CAPTURE);
  if (!reply.ok) {
    throw new Error(`no ${CAPTURE}; run \`just wasm-bench-capture\``);
  }
  const bytes = await reply.arrayBuffer();
  expect(bytes.byteLength).toBeGreaterThan(10_000_000);
  return bytes;
}

const decoder = new TextDecoder();
const span = 2_000_000_000;

// The Worker runs this same engine. Timing it on the page's main thread lets the budget count
// that thread's CPU time and compare it with the reference workload on the same core.
test("a 10 MB capture opens under 300 ms and slices under 15 ms", PERF, async () => {
  const engine = await createEngine(await (await fetch(wasmUrl)).arrayBuffer());
  const bytes = new Uint8Array(await capture());
  const meta = { id: "big", name: "shop-10mb.usprof" };

  const opened = await repeated(3, () => {
    engine.close(0);
    engine.open(0, meta, bytes);
  });
  expectBudget("10 MB capture open", costsOf([opened]), "median", 300);

  const slices = await measure(
    40,
    (at) => {
      const start = Math.floor(((at >> 1) / 20) * span * 0.8);
      const method = at % 2 === 0 ? "profileTree" : "profileFunctions";
      const answer = engine.query(0, method, { profile: "big", range: [start, start + span / 10] });
      // The Worker parses the answer before posting it, so that counts too.
      JSON.parse(decoder.decode(answer.json));
    },
    { warmup: 4 },
  );
  expectBudget("10 MB capture slice query", slices, "median", 15);
});

test("the engine Worker opens and slices the 10 MB capture", PERF, async () => {
  const engine = new EngineClient();
  try {
    const bytes = await capture();
    const started = performance.now();
    const opened = await engine.open(0, { id: "big", name: "shop-10mb.usprof" }, bytes);
    const tree = await engine.query(0, "profileTree", { profile: "big", range: [0, span / 10] });
    expect(opened.value.chunks).toBeGreaterThan(0);
    expect(tree.binary.length).toBeGreaterThan(0);
    // oxlint-disable-next-line no-console -- the benchmark reports its numbers
    console.log(
      `perf 10 MB capture in the Worker: open and one slice took ${Math.round(performance.now() - started)} ms wall, ` +
        `WASM memory ${Math.round(engine.memory / 1e6)} MB`,
    );
  } finally {
    engine.terminate();
  }
});
