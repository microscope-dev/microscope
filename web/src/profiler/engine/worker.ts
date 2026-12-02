/// <reference lib="webworker" />
/**
 * The profiler's engine Worker: it owns the wasm engine and every open capture, so decoding
 * and queries never block the page. JSON is parsed here too, off the main thread.
 */
import wasmUrl from "../../../generated/microscope.wasm?url";
import { createEngine, type Engine, EngineError } from "./engine";
import type { FromWorker, ToWorker } from "./protocol";

declare const self: DedicatedWorkerGlobalScope;

const decoder = new TextDecoder();

// Not awaited at the top: messages arriving while the module loads must find the listener.
// oxlint-disable-next-line unicorn/prefer-top-level-await
const engine: Promise<Engine> = fetch(wasmUrl).then(async (response) => {
  if (!response.ok) {
    throw new Error(`could not load the capture engine: ${response.status}`);
  }
  return createEngine(await response.arrayBuffer());
});

function reply(message: FromWorker, transfer: Transferable[] = []) {
  self.postMessage(message, transfer);
}

self.addEventListener("message", async (event: MessageEvent<ToWorker>) => {
  const request = event.data;
  try {
    const ready = await engine;
    const started = performance.now();
    let value: unknown = null;
    let binary = new ArrayBuffer(0);
    if (request.type === "open") {
      value = ready.open(request.slot, request.meta, new Uint8Array(request.bytes));
    } else if (request.type === "query") {
      const answer = ready.query(request.slot, request.method, request.params);
      value = JSON.parse(decoder.decode(answer.json));
      binary = answer.binary.buffer as ArrayBuffer;
    } else {
      value = ready.close(request.slot);
    }
    const ms = performance.now() - started;
    reply({ id: request.id, ok: true, value, binary, ms, memory: ready.memoryBytes() }, [binary]);
  } catch (error) {
    reply({
      id: request.id,
      ok: false,
      kind: error instanceof EngineError ? error.kind : "failed",
      message: error instanceof Error ? error.message : String(error),
    });
  }
});
