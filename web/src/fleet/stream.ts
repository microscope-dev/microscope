/**
 * Follows POST /api/query/stream: parses its events, and reconnects with backoff when it
 * drops, fails, or goes quiet. Each connection starts a fresh stream that sends every pane
 * again, so nothing is lost across a reconnect.
 */
import { isRecord } from "../api";
import { fleetBody } from "./body";
import { answerOf, type Answers, type QueryKind } from "./model";
import { SseParser } from "./sse";

export type StreamKind = Exclude<QueryKind, "dimensions">;

export type StreamState =
  | { kind: "connecting" }
  | { kind: "live"; watchedMachines: number; newestDataNs: number | null; serverTimeNs: number }
  | { kind: "reconnecting"; attempt: number; delayMs: number; why: string }
  | { kind: "closed"; status: number; why: string };

export type StreamMessage =
  | { type: "state"; state: StreamState }
  | {
      [K in StreamKind]: {
        type: "pane";
        id: string;
        kind: K;
        serverTimeNs: number;
        newestDataNs: number | null;
        value: Answers[K];
      };
    }[StreamKind]
  | { type: "dimensions"; serverTimeNs: number; value: Answers["dimensions"] }
  /** Services could not answer a pane; `message` says why in words a person may read. */
  | { type: "pane_error"; id: string; kind: StreamKind; message: string };

export interface StreamOptions {
  fetch: typeof fetch;
  initialDelayMs: number;
  maxDelayMs: number;
  /** No bytes for this long means the connection is dead; services sends a heartbeat every 15s. */
  idleMs: number;
}

export const STREAM_DEFAULTS: Omit<StreamOptions, "fetch"> = {
  initialDelayMs: 500,
  maxDelayMs: 15_000,
  idleMs: 40_000,
};

/** Answers that retrying cannot fix: the request or the person's access is wrong. */
const FATAL = new Set([400, 401, 403, 404, 413, 422]);

const STREAM_KINDS: ReadonlySet<string> = new Set([
  "flame",
  "over_time",
  "by_machine",
  "breakdown",
]);

/** One event's message for the page, or null for events it does not need. */
export function messageOf(event: string, data: string): StreamMessage | null {
  if (event !== "pane" && event !== "pane_error" && event !== "dimensions" && event !== "status") {
    return null;
  }
  const body = JSON.parse(data) as unknown;
  if (!isRecord(body) || typeof body.serverTimeNs !== "number") {
    throw new Error(`a ${event} event has an unexpected shape`);
  }
  const newestDataNs = typeof body.newestDataNs === "number" ? body.newestDataNs : null;
  if (event === "status") {
    if (body.locked === true) {
      return { type: "state", state: { kind: "closed", status: 403, why: "locked" } };
    }
    return {
      type: "state",
      state: {
        kind: "live",
        watchedMachines: typeof body.watchedMachines === "number" ? body.watchedMachines : 0,
        newestDataNs,
        serverTimeNs: body.serverTimeNs,
      },
    };
  }
  if (event === "pane_error") {
    if (
      typeof body.id !== "string" ||
      typeof body.kind !== "string" ||
      !STREAM_KINDS.has(body.kind) ||
      typeof body.message !== "string"
    ) {
      throw new Error("a pane_error event names no known pane");
    }
    return {
      type: "pane_error",
      id: body.id,
      kind: body.kind as StreamKind,
      message: body.message,
    };
  }
  if (event === "dimensions") {
    return {
      type: "dimensions",
      serverTimeNs: body.serverTimeNs,
      value: answerOf("dimensions", body.data),
    };
  }
  if (
    typeof body.id !== "string" ||
    typeof body.kind !== "string" ||
    !STREAM_KINDS.has(body.kind)
  ) {
    throw new Error("a pane event names no known pane");
  }
  const kind = body.kind as StreamKind;
  return {
    type: "pane",
    id: body.id,
    kind,
    serverTimeNs: body.serverTimeNs,
    newestDataNs,
    value: answerOf(kind, body.data),
  } as StreamMessage;
}

const sleep = (ms: number, signal: AbortSignal) =>
  new Promise<void>((done) => {
    if (signal.aborted) {
      done();
      return;
    }
    const timer = setTimeout(done, ms);
    signal.addEventListener(
      "abort",
      () => {
        clearTimeout(timer);
        done();
      },
      { once: true },
    );
  });

type Outcome =
  | { retry: true; why: string; afterMs?: number }
  | { retry: false; status: number; why: string };

/**
 * Runs until `signal` aborts or services refuses for good, calling `emit` for every state
 * change and message. A connection that got as far as a status event resets the backoff.
 */
export async function followStream(
  body: unknown,
  signal: AbortSignal,
  emit: (message: StreamMessage) => void,
  options: StreamOptions,
): Promise<void> {
  let attempt = 0;
  while (!signal.aborted) {
    emit({ type: "state", state: { kind: "connecting" } });
    let healthy = false;
    // Connections are one after another by design.
    // oxlint-disable-next-line no-await-in-loop
    const outcome = await connect(body, signal, options, (message) => {
      if (message.type === "state" && message.state.kind === "live") {
        healthy = true;
      }
      emit(message);
    });
    if (signal.aborted) {
      return;
    }
    if (!outcome.retry) {
      emit({ type: "state", state: { kind: "closed", status: outcome.status, why: outcome.why } });
      return;
    }
    if (healthy) {
      attempt = 0;
    }
    const delayMs =
      outcome.afterMs ?? Math.min(options.initialDelayMs * 2 ** attempt, options.maxDelayMs);
    attempt += 1;
    emit({ type: "state", state: { kind: "reconnecting", attempt, delayMs, why: outcome.why } });
    // oxlint-disable-next-line no-await-in-loop
    await sleep(delayMs, signal);
  }
}

async function connect(
  body: unknown,
  outer: AbortSignal,
  options: StreamOptions,
  emit: (message: StreamMessage) => void,
): Promise<Outcome> {
  const own = new AbortController();
  const stop = () => own.abort();
  outer.addEventListener("abort", stop, { once: true });
  let idle: ReturnType<typeof setTimeout> | undefined;
  let quiet = false;
  const awake = () => {
    clearTimeout(idle);
    idle = setTimeout(() => {
      quiet = true;
      own.abort();
    }, options.idleMs);
  };
  try {
    awake();
    const response = await options.fetch("/api/query/stream", {
      method: "POST",
      headers: { "Content-Type": "application/json", Accept: "text/event-stream" },
      body: fleetBody(body),
      credentials: "same-origin",
      signal: own.signal,
    });
    if (!response.ok) {
      await response.body?.cancel();
      const wait = Number(response.headers.get("Retry-After"));
      const why = `services answered ${response.status}`;
      if (FATAL.has(response.status)) {
        return { retry: false, status: response.status, why };
      }
      return Number.isInteger(wait) && wait > 0
        ? { retry: true, why, afterMs: wait * 1000 }
        : { retry: true, why };
    }
    if (!response.body) {
      return { retry: true, why: "services sent no stream" };
    }
    const parser = new SseParser();
    const reader = response.body.getReader();
    // Not every body errors when its fetch aborts, so end the read here too.
    own.signal.addEventListener("abort", () => void reader.cancel().catch(() => {}), {
      once: true,
    });
    for (;;) {
      awake();
      // oxlint-disable-next-line no-await-in-loop
      const { done, value } = await reader.read();
      if (done) {
        return { retry: true, why: quiet ? "the stream went quiet" : "the stream ended" };
      }
      for (const event of parser.push(value)) {
        const message = messageOf(event.event, event.data);
        if (message?.type === "state" && message.state.kind === "closed") {
          return { retry: false, status: message.state.status, why: message.state.why };
        }
        if (message) {
          emit(message);
        }
      }
    }
  } catch (error) {
    if (quiet) {
      return { retry: true, why: "the stream went quiet" };
    }
    // A malformed event is retried too: a fresh stream may well be fine, and the page says why.
    return { retry: true, why: error instanceof Error ? error.message : String(error) };
  } finally {
    clearTimeout(idle);
    outer.removeEventListener("abort", stop);
    own.abort();
  }
}
