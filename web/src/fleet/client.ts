/**
 * The page's handle on the fleet query Worker. Answers arrive already checked, as typed
 * arrays moved from the Worker without copying.
 */
import { ApiError, reportUnauthorized } from "../api";
import type { Answers, QueryKind } from "./model";
import type { FromWorker, ToWorker } from "./protocol";
import type { StreamMessage } from "./stream";

type Waiting =
  | { kind: "answer"; resolve: (value: unknown) => void; reject: (error: unknown) => void }
  | { kind: "stream"; on: (message: StreamMessage) => void };

export interface FlushReport {
  flushId: number;
  requested: number;
  flushed: number;
  timedOut: { machineId: number; hostname: string }[];
}

/** What the client needs of a Worker, so tests can stand in for one. */
export type WorkerLike = Pick<Worker, "addEventListener" | "postMessage" | "terminate">;

/** Whether services answered the Worker 401, as when the session expired. */
const unauthorized = (message: FromWorker) =>
  message.type === "answer"
    ? !message.ok && message.failure.status === 401
    : message.message.type === "state" &&
      message.message.state.kind === "closed" &&
      message.message.state.status === 401;

export class FleetClient {
  readonly #worker: WorkerLike;
  readonly #waiting = new Map<number, Waiting>();
  #next = 1;

  constructor(
    worker: WorkerLike = new Worker(new URL("./worker.ts", import.meta.url), { type: "module" }),
  ) {
    this.#worker = worker;
    // A Worker that fails to load or crashes answers nothing again, so everyone waiting hears.
    this.#worker.addEventListener("error", () => this.#fail("the fleet query worker failed"));
    this.#worker.addEventListener("messageerror", () =>
      this.#fail("the fleet query worker sent a message the page could not read"),
    );
    this.#worker.addEventListener("message", (event: MessageEvent<FromWorker>) => {
      const message = event.data;
      if (unauthorized(message)) {
        reportUnauthorized();
      }
      const waiting = this.#waiting.get(message.id);
      if (waiting?.kind === "stream" && message.type === "stream") {
        waiting.on(message.message);
      } else if (waiting?.kind === "answer" && message.type === "answer") {
        this.#waiting.delete(message.id);
        if (message.ok) {
          waiting.resolve(message.value);
        } else {
          const { status, message: text, detail, retryAfter } = message.failure;
          waiting.reject(new ApiError(status, text, detail, retryAfter));
        }
      }
    });
  }

  #send(request: ToWorker) {
    // oxlint-disable-next-line unicorn/require-post-message-target-origin -- a Worker has no origin
    this.#worker.postMessage(request);
  }

  #ask<T>(
    request: { type: "query"; kind: QueryKind; body: unknown } | { type: "flush"; body: unknown },
    signal?: AbortSignal,
  ) {
    const id = this.#next;
    this.#next += 1;
    return new Promise<T>((resolve, reject) => {
      if (signal?.aborted) {
        reject(signal.reason);
        return;
      }
      this.#waiting.set(id, { kind: "answer", resolve: resolve as (v: unknown) => void, reject });
      signal?.addEventListener(
        "abort",
        () => {
          if (this.#waiting.delete(id)) {
            this.#send({ id, type: "cancel" });
            reject(signal.reason);
          }
        },
        { once: true },
      );
      this.#send({ ...request, id } as ToWorker);
    });
  }

  /** One fleet query. Aborting the signal cancels the request in the Worker too. */
  query<K extends QueryKind>(kind: K, body: unknown, signal?: AbortSignal): Promise<Answers[K]> {
    return this.#ask<Answers[K]>({ type: "query", kind, body }, signal);
  }

  /** Asks the scope's agents to send what they hold now. */
  flush(body: unknown, signal?: AbortSignal): Promise<FlushReport> {
    return this.#ask<FlushReport>({ type: "flush", body }, signal);
  }

  /** Follows the live stream until the returned function is called. */
  stream(body: unknown, on: (message: StreamMessage) => void): () => void {
    const id = this.#next;
    this.#next += 1;
    this.#waiting.set(id, { kind: "stream", on });
    this.#send({ id, type: "stream", body });
    return () => {
      if (this.#waiting.delete(id)) {
        this.#send({ id, type: "cancel" });
      }
    };
  }

  #fail(why: string) {
    const waiting = [...this.#waiting.values()];
    this.#waiting.clear();
    for (const each of waiting) {
      if (each.kind === "answer") {
        each.reject(new ApiError(0, why));
      } else {
        each.on({ type: "state", state: { kind: "closed", status: 0, why } });
      }
    }
  }

  terminate() {
    this.#worker.terminate();
    for (const waiting of this.#waiting.values()) {
      if (waiting.kind === "answer") {
        waiting.reject(new ApiError(0, "the fleet query worker was closed"));
      }
    }
    this.#waiting.clear();
  }
}
