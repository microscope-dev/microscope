/**
 * The capture engine: crates/microscope-wasm compiled to wasm32. It exports plain functions
 * over three buffers it owns (input, output, binary), so this glue only copies bytes in and
 * out of linear memory. It runs in the profiler's Worker, and in Node for the parity tests.
 */
import wasmUrl from "../../../generated/microscope.wasm?url";

interface Exports {
  memory: WebAssembly.Memory;
  ms_input(len: number): number;
  ms_validate_dashboard(): number;
  ms_open(slot: number, metaLen: number): number;
  ms_query(slot: number): number;
  ms_close(slot: number): number;
  ms_output(): number;
  ms_output_len(): number;
  ms_binary(): number;
  ms_binary_len(): number;
}

/** The status numbers crates/microscope-wasm returns. */
const STATUS = { 0: "ok", 1: "invalid", 2: "failed" } as const;

export type Failure = "invalid" | "failed";

export class EngineError extends Error {
  readonly kind: Failure;

  constructor(kind: Failure, message: string) {
    super(message);
    this.name = "EngineError";
    this.kind = kind;
  }
}

/** An answer as the engine wrote it: JSON text and the binary columns, both copied out. */
export interface RawAnswer {
  json: Uint8Array;
  binary: Uint8Array;
}

/** What opening a capture reports about the file. */
export interface FileInfo {
  bytes: number | null;
  chunks: number;
  truncated: boolean;
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export interface Engine {
  validateDashboard(json: string): void;
  open(slot: number, meta: { id: string; name: string }, bytes: Uint8Array): FileInfo;
  query(slot: number, method: string, params: unknown): RawAnswer;
  close(slot: number): boolean;
  /** Linear memory in bytes, for leak checks. */
  memoryBytes(): number;
}

const isExports = (value: WebAssembly.Exports): value is WebAssembly.Exports & Exports =>
  value.memory instanceof WebAssembly.Memory &&
  [
    "ms_input",
    "ms_validate_dashboard",
    "ms_open",
    "ms_query",
    "ms_close",
    "ms_output",
    "ms_output_len",
  ].every((name) => typeof value[name] === "function");

const checked = (exports: WebAssembly.Exports): Engine => {
  if (!isExports(exports)) {
    throw new Error("the capture engine is missing its exports");
  }
  return wrap(exports);
};

export async function loadEngine(): Promise<Engine> {
  const response = await fetch(wasmUrl);
  if (!response.ok) {
    throw new Error(`could not load the capture engine: ${response.status}`);
  }
  return createEngine(await response.arrayBuffer());
}

/**
 * Instantiates the engine from compiled module bytes or a compiled module.
 *
 * A trap (running out of memory, or a panic, which aborts) leaves the engine's state
 * mid-call and every later call would fail, so any error that is not the engine's own
 * answer swaps in a fresh instance. The captures open in the old one are gone.
 */
export async function createEngine(source: BufferSource | WebAssembly.Module): Promise<Engine> {
  const module = source instanceof WebAssembly.Module ? source : await WebAssembly.compile(source);
  let current = checked((await WebAssembly.instantiate(module, {})).exports);
  const guard = <T>(call: (engine: Engine) => T): T => {
    try {
      return call(current);
    } catch (error) {
      if (error instanceof EngineError) {
        throw error;
      }
      // Workers may instantiate synchronously, and the call that failed must not return
      // before the engine works again.
      current = checked(new WebAssembly.Instance(module, {}).exports);
      const why = error instanceof Error ? error.message : String(error);
      throw new EngineError(
        "failed",
        `the capture engine crashed (${why}) and restarted, closing every open capture`,
      );
    }
  };
  return {
    validateDashboard: (json) => guard((engine) => engine.validateDashboard(json)),
    open: (slot, meta, bytes) => guard((engine) => engine.open(slot, meta, bytes)),
    query: (slot, method, params) => guard((engine) => engine.query(slot, method, params)),
    close: (slot) => guard((engine) => engine.close(slot)),
    memoryBytes: () => current.memoryBytes(),
  };
}

/** The most bytes one call can pass in: wasm32 addresses and lengths are u32. */
const MOST_INPUT = 0xff_ff_ff_ff;

function wrap(wasm: Exports): Engine {
  // Memory can grow during any call, which detaches old views, so take a fresh view each time.
  // Exports return u32 as a signed i32, so >>> 0 reads offsets past 2 GiB right.
  const bytesAt = (offset: number, length: number) =>
    new Uint8Array(wasm.memory.buffer, offset >>> 0, length >>> 0);

  const put = (parts: readonly Uint8Array[]) => {
    const length = parts.reduce((sum, part) => sum + part.byteLength, 0);
    if (length > MOST_INPUT) {
      throw new EngineError("invalid", "the capture is too big for the browser to open");
    }
    const offset = wasm.ms_input(length);
    const into = bytesAt(offset, length);
    let at = 0;
    for (const part of parts) {
      into.set(part, at);
      at += part.byteLength;
    }
  };

  // slice() copies, so an answer outlives the next call reusing the buffers.
  const take = (status: number): RawAnswer => {
    const json = bytesAt(wasm.ms_output(), wasm.ms_output_len()).slice();
    const binary = bytesAt(wasm.ms_binary(), wasm.ms_binary_len()).slice();
    const kind = STATUS[status as keyof typeof STATUS] ?? "failed";
    if (kind !== "ok") {
      throw new EngineError(kind, decoder.decode(json) || "the capture engine failed");
    }
    return { json, binary };
  };

  return {
    validateDashboard(json) {
      put([encoder.encode(json)]);
      take(wasm.ms_validate_dashboard());
    },
    open(slot, meta, bytes) {
      const head = encoder.encode(JSON.stringify(meta));
      put([head, bytes]);
      const answer = take(wasm.ms_open(slot, head.byteLength));
      return JSON.parse(decoder.decode(answer.json)) as FileInfo;
    },
    query(slot, method, params) {
      put([encoder.encode(JSON.stringify({ method, params: params ?? {} }))]);
      return take(wasm.ms_query(slot));
    },
    close: (slot) => wasm.ms_close(slot) === 1,
    memoryBytes: () => wasm.memory.buffer.byteLength,
  };
}
