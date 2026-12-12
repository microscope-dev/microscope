/// <reference lib="webworker" />
/**
 * The fleet query Worker: it fetches, parses, and checks every fleet answer and follows the
 * live stream, so the page only ever receives typed arrays it can draw.
 */
import { ApiError, failure, NO_ANSWER } from "../api";
import { fleetBody } from "./body";
import { COLUMNS_TYPE, decodeColumns } from "./columns";
import { answerOf, buffersOf, COLUMNAR, QUERY_PATH, type QueryKind } from "./model";
import type { Failure, FromWorker, ToWorker } from "./protocol";
import { followStream, STREAM_DEFAULTS } from "./stream";

declare const self: DedicatedWorkerGlobalScope;

const running = new Map<number, AbortController>();

function reply(message: FromWorker, transfer: Transferable[] = []) {
  self.postMessage(message, transfer);
}

function failureOf(error: unknown): Failure {
  if (error instanceof ApiError) {
    const { status, message, detail, retryAfter } = error;
    return { status, message, detail, retryAfter };
  }
  const message = error instanceof Error ? error.message : String(error);
  return { status: NO_ANSWER, message, detail: null, retryAfter: null };
}

async function post(path: string, body: unknown, accept: string, signal: AbortSignal) {
  let response: Response;
  try {
    response = await fetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json", Accept: accept },
      body: fleetBody(body),
      credentials: "same-origin",
      signal,
    });
  } catch (error) {
    if (signal.aborted) {
      throw error;
    }
    throw new ApiError(NO_ANSWER, `POST ${path}: no answer`);
  }
  if (!response.ok) {
    throw await failure(response, `POST ${path}`);
  }
  return response;
}

async function query(kind: QueryKind, body: unknown, signal: AbortSignal) {
  const columnar = COLUMNAR.has(kind);
  const response = await post(
    QUERY_PATH[kind],
    body,
    columnar ? `${COLUMNS_TYPE}, application/json;q=0.5` : "application/json",
    signal,
  );
  const type = response.headers.get("Content-Type") ?? "";
  const raw = type.startsWith(COLUMNS_TYPE)
    ? decodeColumns(await response.arrayBuffer())
    : (JSON.parse(await response.text()) as unknown);
  return answerOf(kind, raw);
}

async function handle(request: Exclude<ToWorker, { type: "cancel" }>, signal: AbortSignal) {
  if (request.type === "stream") {
    await followStream(
      request.body,
      signal,
      (message) => {
        const transfer = "value" in message ? buffersOf(message.value) : [];
        reply({ id: request.id, type: "stream", message }, transfer);
      },
      { ...STREAM_DEFAULTS, fetch: (...args) => fetch(...args) },
    );
    return;
  }
  const started = performance.now();
  const value =
    request.type === "query"
      ? await query(request.kind, request.body, signal)
      : JSON.parse(
          await (await post("/api/query/flush", request.body, "application/json", signal)).text(),
        );
  reply(
    { id: request.id, type: "answer", ok: true, value, ms: performance.now() - started },
    buffersOf(value),
  );
}

self.addEventListener("message", async (event: MessageEvent<ToWorker>) => {
  const request = event.data;
  if (request.type === "cancel") {
    running.get(request.id)?.abort();
    running.delete(request.id);
    return;
  }
  const controller = new AbortController();
  running.set(request.id, controller);
  try {
    await handle(request, controller.signal);
  } catch (error) {
    if (!controller.signal.aborted) {
      reply({ id: request.id, type: "answer", ok: false, failure: failureOf(error) });
    }
  } finally {
    running.delete(request.id);
  }
});
