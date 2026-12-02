import { EngineError as CaptureError } from "./engine";
import type { FromWorker, ToWorker } from "./protocol";

export { CaptureError };

export interface Answer<T> {
  value: T;
  binary: Uint8Array;
  /** Time the engine spent on the call inside the Worker. */
  ms: number;
}

type Request = ToWorker extends infer R ? (R extends ToWorker ? Omit<R, "id"> : never) : never;

/**
 * The page's handle on the engine Worker. Calls queue in order on the Worker, so a query sent
 * after an open sees the capture. Close it to end the Worker and free its memory.
 */
export class EngineClient {
  readonly #worker: Worker;
  readonly #pending = new Map<number, { resolve: (m: FromWorker) => void }>();
  #next = 1;
  #dead: Error | null = null;
  /** The Worker's wasm memory after its last call, in bytes. */
  memory = 0;

  constructor() {
    this.#worker = new Worker(new URL("./worker.ts", import.meta.url), { type: "module" });
    this.#worker.addEventListener("message", (event: MessageEvent<FromWorker>) => {
      const waiting = this.#pending.get(event.data.id);
      this.#pending.delete(event.data.id);
      waiting?.resolve(event.data);
    });
    this.#worker.addEventListener("error", (event) => {
      event.preventDefault();
      this.#fail(new CaptureError("failed", "the capture engine stopped"));
    });
  }

  #fail(error: Error) {
    this.#dead = error;
    for (const waiting of this.#pending.values()) {
      waiting.resolve({ id: 0, ok: false, kind: "failed", message: error.message });
    }
    this.#pending.clear();
  }

  async #call<T>(request: Request, transfer: Transferable[] = []): Promise<Answer<T>> {
    if (this.#dead) {
      throw this.#dead;
    }
    const id = this.#next;
    this.#next += 1;
    const message = await new Promise<FromWorker>((resolve) => {
      this.#pending.set(id, { resolve });
      this.#worker.postMessage({ ...request, id }, transfer);
    });
    if (!message.ok) {
      throw new CaptureError(message.kind, message.message);
    }
    this.memory = message.memory;
    return { value: message.value as T, binary: new Uint8Array(message.binary), ms: message.ms };
  }

  /** Opens a capture's bytes in a slot. The bytes move to the Worker; do not reuse them. */
  open(slot: number, meta: { id: string; name: string }, bytes: ArrayBuffer) {
    return this.#call<{ bytes: number | null; chunks: number; truncated: boolean }>(
      { type: "open", slot, meta, bytes },
      [bytes],
    );
  }

  query<T>(slot: number, method: string, params: unknown): Promise<Answer<T>> {
    return this.#call<T>({ type: "query", slot, method, params });
  }

  close(slot: number) {
    return this.#call<boolean>({ type: "close", slot });
  }

  /** Resolves once the Worker has loaded the engine, so a page can go offline after. */
  async ready(): Promise<void> {
    // Closing a slot nobody uses is a no-op the Worker answers only once the engine is loaded.
    await this.#call<boolean>({ type: "close", slot: 0xff_ff });
  }

  terminate() {
    this.#worker.terminate();
    this.#fail(new CaptureError("failed", "the capture engine was closed"));
  }
}
