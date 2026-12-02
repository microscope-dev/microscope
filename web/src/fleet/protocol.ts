/** Messages between a page and the fleet query Worker. */
import type { Answers, QueryKind } from "./model";
import type { StreamMessage } from "./stream";

export type ToWorker =
  | { id: number; type: "query"; kind: QueryKind; body: unknown }
  | { id: number; type: "flush"; body: unknown }
  | { id: number; type: "stream"; body: unknown }
  | { id: number; type: "cancel" };

export interface Failure {
  status: number;
  message: string;
  detail: string | null;
  retryAfter: number | null;
}

export type FromWorker =
  | { id: number; type: "answer"; ok: true; value: Answers[QueryKind] | unknown; ms: number }
  | { id: number; type: "answer"; ok: false; failure: Failure }
  | { id: number; type: "stream"; message: StreamMessage };
